"""M5 workbench DOM tests: shell, Inbox, runtime-scoped composer, references and queued controls.

Drives the real ui/ files in Chromium against stubbed /api responses. Set KRINO_UI_ROOT to
test another checkout's ui directory.
"""
import copy
import hashlib
import json
import os
import pathlib
import re
import unittest
from urllib.parse import quote, unquote, urlsplit

from playwright.sync_api import expect, sync_playwright

ROOT = pathlib.Path(os.environ.get("KRINO_UI_ROOT") or pathlib.Path(__file__).resolve().parents[1])
STAMP = "2026-12-05T10:00:00Z"
RAIL = ["Home", "Assistant", "Missions", "Inbox", "Agents", "Workflows", "Projects", "Connections", "Add-ons", "Settings", "Glossary"]
MIME = {".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".json": "application/json", ".woff": "font/woff"}


def review(task_id, blocked=(), identity=None):
    return {"kind": "review", "id": f"review-{task_id}", "task_id": task_id, "code": f"T-{task_id}",
            "title": f"Review {task_id}", "session_id": "asst", "summary": "Ready", "result": "Done",
            "review_identity": identity,
            "accept_blocked_by": [{"kind": "questions", "id": "s1", "reason": reason} for reason in blocked],
            "created_at": STAMP}


def flat(card):
    """The flat needs_you form of a card: the server never puts accept_blocked_by there."""
    return {k: v for k, v in card.items() if k != "accept_blocked_by"}


class WorkbenchHarness(unittest.TestCase):
    """Browser, stubbed /api routing and desk fixture shared by the workbench and Krino UI tests."""

    first_assistant_session_id = "assistant"

    @classmethod
    def setUpClass(cls):
        cls.playwright = sync_playwright().start()
        cls.browser = cls.playwright.chromium.launch(headless=True)

    @classmethod
    def tearDownClass(cls):
        cls.browser.close()
        cls.playwright.stop()

    def setUp(self):
        self.context = self.browser.new_context(viewport={"width": 1440, "height": 900})
        self.context.set_default_timeout(3000)
        self.context.add_init_script("sessionStorage.setItem('krino.token','dom-only')")
        self.page = self.context.new_page()
        self.errors = []
        self.page.on("pageerror", lambda e: self.errors.append(str(e)))
        self.posts = []
        self.bodies = {}
        self.api_errors = {}
        self.api_get = {}
        self.api_post = {}
        self.pending_sends = {}
        self.server_skew_ms = 0
        self.gets = []
        self.queue_after_write = None
        self.detail_session_snapshot = None
        self.held_session_routes = []
        self.hold_desk_once = False
        self.held_desk_routes = []
        self.session_events = {}
        self.on_post = {}
        self.question = {"kind": "questions", "set_id": "s1", "round": 1, "task_id": 7, "code": "T-7",
                         "title": "Pick", "session_id": "asst", "created_at": STAMP,
                         "questions": [{"id": "a", "headline": "Which one?",
                                        "choices": [{"id": "x", "label": "Option X"}]}]}
        self.blocked = review(7, ["A question for this mission is still unanswered"], "wf-7")
        self.free = review(8)
        self.desk = {
            "now": STAMP, "tasks": [
                {"id": 7, "code": "T-7", "title": "Seven", "status": "review", "workspace": "C:\\w"},
                {"id": 8, "code": "T-8", "title": "Eight", "status": "review", "workspace": "C:\\w"}],
            "sessions": [{"id": "asst", "agent_id": "assistant", "status": "idle", "title": "Assistant"}],
            "assistant": {"session_id": "asst", "agent_id": "assistant"},
            "agents": [{"id": "assistant", "name": "Assistant", "role": "Assistant"}],
            "workspaces": [{"id": 1, "name": "W", "path": "C:\\w"}],
            "needs_you": [self.question, flat(self.blocked), flat(self.free)],
            "grouped_needs": [
                {"group_id": "task:7", "kind": "mission", "task_id": 7, "code": "T-7", "title": "Seven",
                 "session_ids": ["asst"], "items": [self.question, self.blocked],
                 "checklist": [{"step": 1, "kind": "questions", "ref": "s1", "label": "Answer: Which one?"},
                               {"step": 2, "kind": "review", "ref": "review-7", "label": "Review Seven"}]},
                {"group_id": "task:8", "kind": "mission", "task_id": 8, "code": "T-8", "title": "Eight",
                 "session_ids": ["asst"], "items": [self.free], "checklist": []}],
            "workflows": [{"id": "wf1", "name": "Ship it", "revision": 1, "definition": {"steps": []}}],
            "workflow_runs": [], "watches": [], "routines": [], "standing_queues": [], "board": [],
            "schedules": [], "addons": [],
            "settings": {"product_name": "Krino", "home_name": "Home", "assistant_name": "Assistant",
                         "operator": "Pat", "accent": "#5b5bd6"}}
        self.page.route("**/*", self.route)

    def tearDown(self):
        self.context.close()
        self.assertEqual(self.errors, [], "Browser exceptions")

    def route(self, route):
        request = route.request
        path = unquote(urlsplit(request.url).path)
        if path.startswith("/api/message-intents/"):
            key = path.rsplit("/", 1)[-1]
            row = self.pending_sends.get(key)
            if row is None:
                route.fulfill(status=404, json={"error": {"code": "NOT_FOUND", "message": "No saved send"}})
                return
            now = self.server_ms(request)
            if row["status"] == "pending" and now >= row["deadline"]:
                row.update(status="sent", delivery="next_tool_result")
            if request.method == "DELETE":
                self.posts.append(("DELETE", path))
                if row["status"] == "pending":
                    row["status"] = "cancelled"
            route.fulfill(json={**row, "server_now": now})
            return
        if not path.startswith("/api/"):
            name = path.lstrip("/") or "index.html"
            file = ROOT / "ui" / name
            if name.startswith("ui/modules/"):
                file = ROOT / name
            route.fulfill(status=200, body=file.read_bytes(),
                          content_type=MIME.get(file.suffix, "text/plain"))
            return
        if request.method != "GET":
            self.posts.append((request.method, path))
            self.bodies[path] = request.post_data_json if request.post_data else None
            if path in self.on_post:
                self.on_post[path]()
            if path in self.api_errors:
                status, code, message = self.api_errors[path]
                if self.queue_after_write is not None:
                    self.desk["sessions"][0]["queued_messages"] = self.queue_after_write
                    self.queue_after_write = None
                route.fulfill(status=status, json={"error": {"code": code, "message": message}})
                return
            if path == "/api/questions/s1/answers":
                self.answer_question()
            elif path == "/api/sessions/asst/queue/edit":
                item = next((item for item in self.desk["sessions"][0].get("queued_messages", [])
                             if item["id"] == self.bodies[path]["id"]), None)
                if item:
                    item["text"] = self.bodies[path]["text"]
            elif path == "/api/sessions/asst/queue/remove":
                queued = self.desk["sessions"][0].get("queued_messages", [])
                self.desk["sessions"][0]["queued_messages"] = [
                    item for item in queued if item["id"] != self.bodies[path]["id"]]
            receipt = {"ok": True}
            if path.endswith("/message") and "request_id" in (self.bodies[path] or {}):
                receipt["request_id"] = self.bodies[path]["request_id"]
                if self.bodies[path].get("undo"):
                    key = receipt["request_id"]
                    now = self.server_ms(request)
                    receipt = {**self.pending_sends.setdefault(key, {
                        "request_id": key, "status": "pending", "deadline": now + 5000,
                        "session_id": self.bodies[path].get("session_id") or (
                            self.first_assistant_session_id if path == "/api/assistant/message" else path.split("/")[-2])}),
                        "server_now": now}
            route.fulfill(json=self.api_post.get(path, receipt))
            return
        if path == "/api/assistant/history":
            route.fulfill(json={"history": self.desk["assistant"].get("history", []), "next": None})
            return
        if path == "/api/desk":
            snapshot = {**self.desk, "now": self.server_ms(request)}
            if self.hold_desk_once:
                self.hold_desk_once = False
                self.held_desk_routes.append((route, copy.deepcopy(snapshot)))
                return
            route.fulfill(json=snapshot)
        elif path.startswith("/api/sessions/"):
            if self.held_session_routes is not None:
                snapshot = self.detail_session_snapshot
                if snapshot is not None:
                    self.detail_session_snapshot = None
                    self.held_session_routes.append((route, copy.deepcopy(snapshot)))
                    return
            session_id = unquote(path.rsplit("/", 1)[-1])
            session = next((item for item in self.desk["sessions"] if item["id"] == session_id), None)
            route.fulfill(json={"session": session, "events": self.session_events.get(session_id, []), "output": [], "runs": []})
        elif path in self.api_get:
            self.gets.append(path)
            status, payload = self.api_get[path]
            route.fulfill(status=status, json=payload)
        else:
            route.fulfill(json={})

    def server_ms(self, request):
        return request.frame.evaluate("Date.now()") + self.server_skew_ms

    def answer_question(self):
        """What the server does once the question is answered: the card leaves and the Accept blocker clears."""
        self.blocked["accept_blocked_by"] = []
        self.desk["needs_you"] = [flat(self.blocked), flat(self.free)]
        group = self.desk["grouped_needs"][0]
        group["items"] = [self.blocked]
        group["checklist"] = group["checklist"][1:]

    def open(self, fragment="#/"):
        self.page.goto("https://krino.test/" + fragment)
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")

    def open_project_tab(self, name):
        """Channel, Routines, Memory and Workflows sit under More on the project page; the others are direct tabs."""
        direct = self.page.locator("#project-tabs > [role=tab]").filter(has_text=name)
        if direct.count():
            direct.first.click()
            return
        self.page.locator("#project-more-toggle").click()
        self.page.locator("#project-more-menu").get_by_role("tab", name=name, exact=True).click()

    def open_activity(self):
        self.open("#/")
        if not self.page.locator("#inspector").evaluate("(e) => e.open"):
            self.page.locator("#inspector-toggle").click()
        expect(self.page.locator("#inspector-body")).to_be_visible()

    def overflow(self):
        return self.page.evaluate("document.documentElement.scrollWidth - document.documentElement.clientWidth")

class WorkbenchTests(WorkbenchHarness):
    def send_after_undo_window(self, action=None):
        with self.page.expect_response("**/api/assistant/message", timeout=10000):
            (action or self.page.locator("#sv-send").click)()
        if "/api/assistant/message" not in self.api_errors:
            expect(self.page.locator("#pending-sends .toast")).to_have_count(0, timeout=10000)

    def test_rail_has_workspace_destinations_and_arrow_navigation(self):
        self.open()
        links = self.page.locator("#rail a.rail-link")
        self.assertEqual(links.count(), len(RAIL))
        for i, name in enumerate(RAIL):
            self.assertIn(name, links.nth(i).inner_text())
        expect(links.nth(0)).to_have_attribute("aria-current", "page")
        links.nth(0).focus()
        self.page.keyboard.press("ArrowDown")
        expect(links.nth(1)).to_be_focused()
        self.page.keyboard.press("End")
        expect(links.last).to_be_focused()
        self.page.locator("#rail-inbox").click()
        expect(self.page).to_have_url("https://krino.test/#/inbox")
        expect(self.page.locator("#rail-inbox")).to_have_attribute("aria-current", "page")
        expect(self.page.locator("#rail-badge")).to_have_text("3")

    def test_human_task_card_saves_result_through_complete_human(self):
        card = {"kind": "human_task", "task_id": 9, "code": "T-9", "title": "Merge the PR",
                "brief": "Merge it once CI is green.", "done_when": "Merged",
                "assigned_to": "Ada", "due_at": STAMP, "workspace_id": 1,
                "output_schema": {"type": "object", "required": ["merged"],
                                  "properties": {"merged": {"type": "boolean"}}}}
        self.desk["tasks"].append({"id": 9, "code": "T-9", "title": "Merge the PR", "status": "open",
                                   "workspace": "C:\\w", "owner_kind": "person", "assigned_to": "Ada"})
        self.desk["needs_you"].append(card)
        self.desk["grouped_needs"].append(
            {"group_id": "task:9", "kind": "mission", "task_id": 9, "code": "T-9",
             "title": "Merge the PR", "session_ids": [], "items": [card],
             "checklist": [{"step": 1, "kind": "human_task", "ref": 9,
                            "label": "Do this task yourself, then save the result: Merge the PR"}]})
        self.open("#/inbox")
        human = self.page.locator(".need-human-task")
        expect(human).to_be_visible()
        expect(human).to_contain_text("Assigned to Ada")
        expect(human).to_contain_text("Expected result shape")
        expect(human).to_contain_text('"merged"')
        # Empty save is refused inline, without a request.
        human.get_by_role("button", name="Save & complete").click()
        expect(human.locator(".human-task-error")).to_contain_text("Write the result first")
        self.assertNotIn(("POST", "/api/tasks/9/complete-human"), self.posts)
        human.get_by_label("Result for T-9").fill('{"merged": true}')
        human.get_by_role("button", name="Save & complete").click()
        expect(human).to_contain_text("Saved. The task is complete.")
        self.assertIn(("POST", "/api/tasks/9/complete-human"), self.posts)
        self.assertEqual(self.bodies["/api/tasks/9/complete-human"], {"result": '{"merged": true}'})

    def test_palette_opens_with_ctrl_k_searches_and_jumps(self):
        self.open()
        self.page.keyboard.press("Control+k")
        expect(self.page.locator("#palette")).to_be_visible()
        self.page.locator("#palette-input").fill("ship")
        option = self.page.locator("#palette-list [role=option]").first
        expect(option).to_contain_text("Ship it")
        self.page.keyboard.press("Enter")
        expect(self.page.locator("#palette")).not_to_be_visible()
        self.assertIn("workflow", self.page.url)

    def test_composer_mention_picker_supports_keyboard_selection_and_typed_fallback(self):
        self.desk["agents"].append({"id": "writer", "name": "Writer", "role": "Writes"})
        self.desk["addons"] = [{"id": "engineering", "name": "Engineering pack", "kind": "pack"}]
        self.open("#/assistant")
        composer = self.page.locator("#sv-msg")
        composer.fill("Ask @wr")
        picker = self.page.locator("[data-composer-picker='sv-msg']")
        expect(picker).to_be_visible()
        option = picker.locator("[role=option]", has_text="Writer")
        expect(option).to_be_visible()
        self.page.keyboard.press("ArrowDown")
        self.page.keyboard.press("Enter")
        chip = self.page.locator("[data-composer-refs='sv-msg'] [data-kind='agent'][data-id='writer']")
        expect(chip).to_contain_text("Writer")
        chip.locator("button").click()
        expect(composer).not_to_contain_text("@Writer")
        composer.fill("Ask @wr")
        expect(picker).to_be_visible()
        self.page.keyboard.press("ArrowDown")
        self.page.keyboard.press("Enter")
        expect(picker).to_be_hidden()
        expect(chip).to_contain_text("Writer")
        self.send_after_undo_window()
        body = self.bodies["/api/assistant/message"]
        self.assertIn("Ask @Writer", body["text"])
        self.assertIn('agent:writer "Writer"', body["text"])
        expect(composer).to_have_value("")
        composer.fill("Ask @missing plainly")
        self.send_after_undo_window()
        expect(composer).to_have_value("")
        self.assertEqual(self.bodies["/api/assistant/message"]["text"], "Ask @missing plainly")

    def test_composer_mention_picker_navigates_up_and_closes_with_escape(self):
        self.desk["agents"].append({"id": "writer", "name": "Writer", "role": "Writes"})
        self.desk["addons"] = [{"id": "engineering", "name": "Engineering pack", "kind": "pack"}]
        self.open("#/assistant")
        composer = self.page.locator("#sv-msg")
        composer.fill("@")
        picker = self.page.locator("[data-composer-picker='sv-msg']")
        expect(picker.locator("[role=option]")).to_have_count(5)
        self.page.keyboard.press("ArrowUp")
        expect(picker.locator("[role=option][aria-selected='true']")).to_have_count(1)
        self.page.keyboard.press("Escape")
        expect(picker).to_be_hidden()
        expect(composer).to_have_value("@")

    def test_ctrl_enter_sends_plain_text_without_accepting_open_picker(self):
        self.desk["agents"].append({"id": "writer", "name": "Writer", "role": "Writes"})
        self.open("#/assistant")
        composer = self.page.locator("#sv-msg")
        composer.fill("Ask @wr")
        expect(self.page.locator("[data-composer-picker='sv-msg']")).to_be_visible()
        self.send_after_undo_window(lambda: composer.press("Control+Enter"))
        expect(composer).to_have_value("")
        self.assertEqual(self.bodies["/api/assistant/message"]["text"], "Ask @wr")
        expect(self.page.locator("[data-composer-refs='sv-msg'] > *")).to_have_count(0)

    def test_composer_mentions_keep_each_catalog_type_and_id_in_the_request(self):
        self.desk["addons"] = [{"id": "engineering", "name": "Engineering pack", "kind": "pack"}]
        self.open("#/assistant")
        composer = self.page.locator("#sv-msg")
        picks = (
            ("Agent @ass", "agent", "assistant", "Assistant"),
            ("Project @w", "project", "1", "W"),
            ("Workflow @ship", "workflow", "wf1", "Ship it"),
            ("Add-on @eng", "addon", "engineering", "Engineering pack"),
        )
        for index, (text, kind, item_id, label) in enumerate(picks):
            if index:
                composer.press("End")
                composer.type(f" {text}")
            else:
                composer.fill(text)
            self.page.locator(
                f"[data-composer-picker='sv-msg'] [role=option]"
                f"[data-kind='{kind}'][data-id='{item_id}']", has_text=label).click()
        self.send_after_undo_window()
        expect(composer).to_have_value("")
        body = self.bodies["/api/assistant/message"]["text"]
        for kind, item_id, label in ((p[1], p[2], p[3]) for p in picks):
            self.assertIn(f'{kind}:{item_id} "{label}"', body)

    def test_reference_chips_follow_their_token_occurrence_and_drop_manual_deletions(self):
        self.desk["agents"].extend([
            {"id": "writer-east", "name": "Writer", "role": "East"},
            {"id": "writer-west", "name": "Writer", "role": "West"},
        ])
        self.open("#/assistant")
        composer = self.page.locator("#sv-msg")
        composer.fill("First @east")
        self.page.locator("[data-composer-picker='sv-msg'] [data-id='writer-east'][role=option]").click()
        composer.press("End")
        composer.type("then @west")
        self.page.locator("[data-composer-picker='sv-msg'] [data-id='writer-west'][role=option]").click()
        composer.evaluate("(el) => el.setSelectionRange(0, 0)")
        composer.type("Prefix ")
        expect(composer).to_have_value("Prefix First @Writer then @Writer ")
        self.send_after_undo_window()
        expect(composer).to_have_value("")
        body = self.bodies["/api/assistant/message"]["text"]
        self.assertEqual(body.count('agent:writer-east "Writer"'), 1)
        self.assertEqual(body.count('agent:writer-west "Writer"'), 1)

        composer.fill("Only @east")
        self.page.locator("[data-composer-picker='sv-msg'] [data-id='writer-east'][role=option]").click()
        composer.fill("Token removed by hand")
        expect(self.page.locator("[data-composer-refs='sv-msg'] [data-id='writer-east']")).to_have_count(0)
        self.send_after_undo_window()
        expect(composer).to_have_value("")
        self.assertEqual(self.bodies["/api/assistant/message"]["text"], "Token removed by hand")

    def test_edited_brief_does_not_duplicate_existing_canonical_reference_context(self):
        self.desk["agents"].append({"id": "writer", "name": "Writer", "role": "Writes"})
        self.open()
        self.page.locator("#btn-new").click()
        brief = self.page.locator("#nw-brief")
        brief.fill('Inspect it\n\nReferences: agent:writer "Writer"\n@wr')
        self.page.locator("[data-composer-picker='nw-brief'] [data-id='writer'][role=option]").click()
        self.page.locator("#nw-convo").click()
        prompt = self.bodies["/api/sessions"]["prompt"]
        self.assertEqual(prompt.count('agent:writer "Writer"'), 1)
        self.assertIn("Inspect it", prompt)

    def test_selected_reference_survives_navigation_and_remains_bound_to_its_occurrence(self):
        self.desk["agents"].append({"id": "writer", "name": "Writer", "role": "Writes"})
        self.open("#/assistant")
        composer = self.page.locator("#sv-msg")
        composer.fill("Ask @wr")
        self.page.locator("[data-composer-picker='sv-msg'] [data-id='writer'][role=option]").click()
        self.page.goto("https://krino.test/#/inbox")
        expect(self.page.locator("#view-inbox")).to_be_visible()
        self.page.goto("https://krino.test/#/session/asst")
        composer = self.page.locator("#sv-msg")
        expect(composer).to_have_value("Ask @Writer ")
        expect(self.page.locator("[data-composer-refs='sv-msg'] [data-id='writer']")).to_be_visible()
        self.send_after_undo_window()
        expect(composer).to_have_value("")
        self.assertIn('agent:writer "Writer"', self.bodies["/api/assistant/message"]["text"])

    def test_mission_assignment_follows_runtime_overrides_without_sending_defaults(self):
        self.desk["agents"][0].update(tool="worker", model="tier:fast")
        self.desk["agents"].append({"id": "dev", "name": "Dev", "tool": "direct"})
        self.desk["runtimes"] = [
            {"id": "direct", "name": "Team desk", "driver": "relay", "capabilities": {"dispatch_only": True},
             "config": {"url": "https://private.example", "cli": "bad --arg=private"}},
            {"id": "worker", "name": "Build", "driver": "relay", "tiers": {"fast": "worker-fast"},
             "config": {"machine_id": "build-01", "cli": "/opt/private/bin/opencode"}},
            {"id": "server", "name": "Studio", "driver": "opencode-server", "tiers": {"fast": "studio-fast"},
             "config": {"url": "https://private.example"}},
            {"id": "local", "name": "Editor", "driver": "custom-acp", "config": {"executable": r"C:\private\edit.exe"}},
        ]
        self.open()
        self.page.locator("#btn-new").click()
        self.page.locator("#nw-brief").fill("Review the draft")
        assignment = self.page.locator("#new-form [data-runtime-pills]")
        expect(assignment).to_be_visible()
        expect(self.page.locator("#nw-agent")).to_have_value("assistant")
        expect(self.page.locator("#nw-model-field")).not_to_be_visible()
        expect(self.page.locator("#nw-done")).not_to_be_visible()
        expect(assignment.locator("div")).to_have_text(["opencode · build-01", "worker-fast · Guarded"])
        self.page.locator("#nw-agent").select_option("dev")
        expect(assignment.locator("div")).to_have_text(
            ["Relay CLI (dispatch-only) · Team desk", "CLI default · Guarded"])
        self.page.locator("#nw-agent").select_option("assistant")
        self.page.locator("#nw-more summary").click()
        tool = self.page.locator("#nw-tool")
        tool.select_option("server")
        expect(assignment.locator("div")).to_have_text(
            ["OpenCode Server (dispatch-only) · Studio", "studio-fast · Guarded"])
        expect(assignment).not_to_contain_text("private")
        tool.select_option("local")
        expect(assignment).to_contain_text("Krino host")
        expect(assignment).to_contain_text("edit.exe")
        expect(assignment).to_contain_text("Check model")
        expect(self.page.locator("#nw-start")).to_be_disabled()
        tool.select_option("")
        self.page.locator("#nw-more summary").click()
        expect(assignment).to_contain_text("worker-fast")
        self.assertEqual([p for p in self.posts if not p[1].endswith("/stream-ticket")], [])
        self.page.locator("#nw-start").click()
        expect(self.page.locator("#dlg-new")).not_to_be_visible()
        self.assertEqual([p for p in self.posts if not p[1].endswith("/stream-ticket")], [("POST", "/api/tasks")])
        self.assertEqual(self.bodies["/api/tasks"], {
            "brief": "Review the draft", "workspace": "C:\\w", "agent": "assistant", "auto": True})

    def test_reviewed_mission_requires_a_distinct_agent_and_retries_the_same_request(self):
        self.desk["agents"] = [
            {"id": "lead", "name": "Author", "tool": "copilot"},
            {"id": "reader", "name": "Reader", "tool": "peer"},
            {"id": "gone", "name": "Former", "archived": True},
        ]
        self.desk["runtimes"] = [
            {"id": "copilot", "name": "Copilot", "driver": "copilot"},
            {"id": "peer", "name": "Review machine", "driver": "relay",
             "config": {"machine_id": "build-01", "cli": "/private/bin/opencode"}},
        ]
        self.open()
        page = self.page
        page.locator("#btn-new").click()
        page.locator("#nw-brief").fill("Prepare a forecast")
        page.locator("#nw-agent").select_option("lead")
        page.locator("#nw-review").check()
        reviewer = page.locator("#nw-reviewer")
        start = page.locator("#nw-start")
        expect(reviewer).to_have_value("")
        expect(reviewer.locator("option")).to_have_count(2)
        for button in ["#nw-start", "#nw-board", "#nw-convo"]:
            expect(page.locator(button)).to_be_disabled()
        reviewer.select_option("reader")
        expect(page.locator("#nw-reviewer-hint")).to_contain_text("opencode · build-01")
        expect(page.locator("#nw-reviewer-hint")).not_to_contain_text("private")
        expect(start).to_be_enabled()
        page.locator("#nw-agent").select_option("reader")
        expect(start).to_be_disabled()
        page.locator("#nw-brief").press("Control+Enter")
        expect(page.locator("#dlg-new")).to_be_visible()
        page.locator("#nw-agent").select_option("lead")
        expect(reviewer).to_have_value("reader")
        page.locator("#nw-more summary").click()
        page.locator("#nw-done").fill("Show variance")
        page.locator("#nw-priority").select_option("p1")
        expect(start).to_be_disabled()
        expect(page.locator("#nw-review-error")).to_contain_text("priority")
        page.locator("#nw-priority").select_option("p2")
        expect(start).to_be_enabled()
        path = "/api/reviewed-missions"
        self.assertFalse([p for _, p in self.posts if p in (path, "/api/tasks", "/api/sessions")])
        self.api_errors[path] = (503, "BUSY", "Try again")
        start.click()
        expect(start).to_be_enabled()
        original = dict(self.bodies[path])
        self.assertTrue(original["request_id"])
        self.assertEqual(original, {
            "workspace": r"C:\w", "agent": "lead", "reviewer": "reader",
            "brief": "Prepare a forecast", "done_when": "Show variance", "request_id": original["request_id"]})
        page.keyboard.press("Escape")
        page.locator("#btn-new").click()
        expect(page.locator("#nw-review")).to_be_checked()
        expect(reviewer).to_have_value("reader")
        del self.api_errors[path]
        run = {"id": "rev1", "workflow_id": "wf1", "status": "running",
               "definition": {"steps": []}, "steps": [], "created_at": STAMP}
        self.api_post[path] = {"run": run}
        self.api_get["/api/workflow-runs/rev1"] = (200, {"run": run})
        start.click()
        expect(page).to_have_url("https://krino.test/#/workflow-run/rev1")
        self.assertEqual(self.bodies[path], original)
        self.assertEqual([p for _, p in self.posts if p in (path, "/api/tasks", "/api/sessions")], [path, path])

    def test_reviewed_mission_rows_survive_rework_and_history(self):
        workspace, other = r"C:\w", r"C:\other"
        self.desk.update(
            agents=[{"id": "lead", "name": "Author", "tool": "copilot"},
                    {"id": "reader", "name": "Reader", "tool": "copilot"}],
            workspaces=[{"id": 1, "name": "W", "path": workspace},
                        {"id": 2, "name": "Other", "path": other}],
            needs_you=[], grouped_needs=[], workflow_runs=[])
        title = "Prepare a forecast"

        def task(tid, status, path=workspace, step_id=None):
            return {"id": tid, "code": f"T-{tid}", "status": status, "title": title,
                    "workspace": path, "workflow_step_run_id": step_id, "updated_at": STAMP,
                    "agent_id": "lead", "ready": status == "open"}

        native = [task(50, "open"), task(51, "active", step_id=901)]

        def attempt(tid, status, mission, path=workspace):
            return {**task(tid, status, path, tid + 1000), "reviewed_mission": dict(mission)}

        def summary(run, stage, status, tid):
            return {"run_id": run, "status": status, "stage": stage, "title": title,
                    "done_when": "Explain variance", "lead": "lead", "reviewer": "reader",
                    "current_task_id": tid, "fixed_team": status in ("running", "gate"),
                    "updated_at": STAMP}

        same = attempt(20, "active", summary("same-title", "lead", "running", 20))
        separate = attempt(21, "active", summary("other-title", "lead", "running", 21), other)
        page = self.page
        row = lambda: page.locator('#work-board [data-reviewed-run="older-run"]')

        def phase(history, stage, status, current, expected_column, label):
            m = summary("older-run", stage, status, current)
            self.desk["tasks"] = [attempt(tid, state, m) for tid, state in history] + native + [same, separate]
            page.evaluate("async () => (await import('/ui/modules/core.js')).poll()")
            expect(row()).to_have_count(1)
            expect(row().locator("[data-board-status]")).to_have_attribute("data-board-status", expected_column)
            expect(row()).to_contain_text(label)
            expect(row()).to_contain_text("Lead: Author")
            expect(page.locator('#work-board [data-reviewed-run="same-title"]')).to_have_count(1)
            expect(page.locator('#work-board [data-reviewed-run="other-title"]')).to_have_count(1)
            expect(page.locator("#work-count")).to_have_text(f"{4 if status in ('completed', 'cancelled') else 5} open")
            # No attempt card sneaks into the board, while plain and general-workflow tasks still do.
            expect(page.locator("#work-board .tchip")).to_have_count(5)

        self.desk["tasks"] = [attempt(1, "active", summary("older-run", "lead", "running", 1))] + native + [same, separate]
        self.open("#/missions")
        phase([(1, "active")], "lead", "running", 1, "working", "Lead stage")
        phase([(1, "done"), (2, "active")], "review", "running", 2, "working", "Review by Reader")
        phase([(1, "done"), (2, "done")], "decision", "gate", None, "needs", "Your decision")
        phase([(1, "done"), (2, "done"), (3, "active")], "lead", "running", 3, "working", "Lead stage")
        history = [(1, "done"), (2, "done"), (3, "done"), (4, "active")]
        phase(history, "review", "running", 4, "working", "Review by Reader")
        expect(page.locator("#counts")).to_contain_text("5 open missions")
        page.locator("#project-filter").select_option(workspace)
        expect(page.locator('#work-board [data-reviewed-run="other-title"]')).to_have_count(0)
        expect(page.locator("#work-count")).to_have_text("4 open")
        reviewed_tasks = self.desk["tasks"][:4]
        self.api_get["/api/tasks/4"] = (200, {"task": reviewed_tasks[-1], "subtasks": [], "messages": []})
        project = {"id": 1, "path": workspace, "name": "W", "missions_open": 4, "working": 3}
        self.api_get["/api/projects/1"] = (200, {"project": project,
            "missions": [t for t in self.desk["tasks"] if t["workspace"] == workspace]})
        self.open("#/projects/1")
        # The run is deliberately absent from the desk's recent workflow_runs list.
        # The existing run API and attempt history still resolve all four native tasks.
        definition = {"steps": [{"key": "lead", "kind": "task", "role": "lead", "depends_on": []},
                                {"key": "review", "kind": "task", "role": "reviewer", "depends_on": ["lead"]},
                                {"key": "decision", "kind": "gate", "depends_on": ["review"]}]}
        steps = [{"id": tid + 1000, "step_key": "lead" if tid in (1, 3) else "review",
                  "kind": "task", "task_id": tid, "attempt": 1, "generation": 1 if tid < 3 else 2,
                  "status": "running" if tid == 4 else "done"} for tid in (1, 2, 3, 4)]
        run = {"id": "older-run", "workflow_id": "wf1", "workspace": workspace,
               "status": "running", "created_at": STAMP, "definition_revision": 1,
               "definition": definition, "steps": steps}
        self.api_get["/api/workflow-runs/older-run"] = (200, {"run": run})
        self.open("#/projects/1")
        project_row = page.locator('#project-overview [data-ov-group] [data-reviewed-run="older-run"]')
        expect(project_row).to_have_count(1)
        expect(project_row.locator('[data-ov="who"]')).to_have_text("Author")
        project_row.locator("a.row-title").click()
        expect(page).to_have_url("https://krino.test/#/workflow-run/older-run")
        page.reload()
        detail = page.locator("#workflow-run-detail")
        detail.get_by_text("Attempt history", exact=True).click()
        for tid in (1, 2, 3, 4):
            expect(detail.locator(".workflow-graph").get_by_role("button", name=f"T-{tid}", exact=True)).to_be_visible()
        detail.locator(".workflow-graph").get_by_role("button", name="T-4", exact=True).click()
        expect(page.locator("#task-body")).to_contain_text("T-4")
        expect(page.locator("#task-body").get_by_role("button", name="Reassign…")).to_have_count(0)
        page.keyboard.press("Escape")
        self.open("#/missions")
        page.locator("#project-filter").select_option("")
        phase([(tid, "done") for tid, _ in history], "decision", "completed", None, "done", "Approved")
        phase([(1, "cancelled")], "lead", "cancelled", None, "done", "Cancelled")
        expect(page.locator("#counts")).to_contain_text("4 open missions")
        expect(page.locator("#work-board").get_by_role("button", name="T-50: Prepare a forecast, Author")).to_be_visible()
        self.assertEqual(self.posts, [])

    def test_missing_reviewer_does_not_silently_change_assignment(self):
        self.desk["agents"].append({"id": "peer", "name": "Peer"})
        self.open()
        self.page.locator("#btn-new").click()
        self.page.locator("#nw-brief").fill("Prepare a forecast")
        self.page.locator("#nw-review").check()
        self.page.locator("#nw-reviewer").select_option("peer")
        self.desk["agents"][-1]["archived"] = True
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        self.page.locator("#btn-new").click()
        expect(self.page.locator("#nw-review")).to_be_checked()
        expect(self.page.locator("#nw-start")).to_be_disabled()
        expect(self.page.locator("#nw-review-error")).to_contain_text("second active agent")
        self.page.locator("#nw-review").uncheck()
        expect(self.page.locator("#nw-start")).to_be_enabled()
        expect(self.page.locator("#nw-board")).to_be_enabled()
        expect(self.page.locator("#nw-convo")).to_be_enabled()

    def test_team_assign_keyboard_preserves_draft_and_project_for_native_cli(self):
        self.desk["agents"] = [
            {"id": "author", "name": "Author", "role": "Writer", "tool": "copilot", "permissions": "guarded"},
            {"id": "reader", "name": "Reader", "role": "Checks work", "tool": "dispatch", "model": "native-model"},
            {"id": "former", "name": "Former", "role": "Archived", "archived": True},
        ]
        self.desk["runtimes"] = [
            {"id": "copilot", "name": "Copilot", "driver": "copilot", "builtin": True},
            {"id": "dispatch", "name": "Dispatch", "driver": "opencode-server",
             "config": {"url": "https://private.example"}, "capabilities": {"dispatch_only": True}},
        ]
        self.desk["workspaces"].append({"id": 2, "name": "Second", "path": r"C:\second"})
        self.open()
        self.page.locator("#btn-new").click()
        self.page.locator("#nw-brief").fill("Keep this draft")
        self.page.locator("#nw-ws").fill(r"C:\second")
        self.page.keyboard.press("Escape")
        self.page.evaluate("location.hash = '#/agents'")
        cards = self.page.locator("#agents-roster")
        assign = cards.get_by_role("button", name="Assign to Reader")
        expect(assign).to_be_visible()
        expect(cards.locator("a button")).to_have_count(0)
        expect(cards.get_by_role("button", name="Assign to Former")).to_have_count(0)
        assign.focus()
        assign.press("Enter")
        expect(self.page.locator("#nw-brief")).to_have_value("Keep this draft")
        expect(self.page.locator("#nw-ws")).to_have_value(r"C:\second")
        expect(self.page.locator("#nw-agent")).to_have_value("reader")
        pills = self.page.locator("#new-form [data-runtime-pills]")
        expect(pills).to_contain_text("OpenCode Server (dispatch-only) · Dispatch")
        expect(pills).to_contain_text("native-model")
        expect(self.page.locator("#nw-start")).to_be_enabled()
        self.page.locator("#nw-start").click()
        expect(self.page.locator("#dlg-new")).not_to_be_visible()
        self.assertEqual(self.bodies["/api/tasks"], {
            "agent": "reader", "brief": "Keep this draft", "workspace": r"C:\second", "auto": True})
        self.assertEqual([p for _, p in self.posts if p in ("/api/tasks", "/api/reviewed-missions", "/api/sessions")], ["/api/tasks"])

    def test_paired_assignment_blocks_invalid_lead_and_reviewer_then_starts_once(self):
        self.desk["agents"] = [
            {"id": "local", "name": "Local", "tool": "copilot"},
            {"id": "pair", "name": "Paired", "tool": "paired", "model": "opencode/model"},
            {"id": "missing_tools", "name": "No tools", "tool": "tools", "model": "opencode/model"},
            {"id": "missing_folder", "name": "No folder", "tool": "folder", "model": "opencode/model"},
            {"id": "missing_model", "name": "No model", "tool": "paired", "model": "flat"},
        ]
        self.desk["machine_choices"] = [{"id": "worker-a", "name": "Build machine"}]
        self.desk["workspaces"][0]["remote_dirs"] = {"paired": "/project"}
        common = {"machine_id": "worker-a", "cli": "opencode", "adapter": "opencode"}
        self.desk["runtimes"] = [
            {"id": "copilot", "name": "Copilot", "driver": "copilot", "builtin": True},
            {"id": "paired", "name": "Paired CLI", "driver": "relay", "config": {**common, "worker_tools": True}},
            {"id": "tools", "name": "Broken tools", "driver": "relay",
             "config": {**common, "worker_tools": False, "default_workdir": "/project"}},
            {"id": "folder", "name": "Folderless", "driver": "relay",
             "config": {**common, "worker_tools": True}},
        ]
        self.open()
        page = self.page
        page.locator("#btn-new").click()
        page.locator("#nw-brief").fill("Review this outcome")
        lead = page.locator("#nw-agent")
        reviewer = page.locator("#nw-reviewer")
        start = page.locator("#nw-start")
        error = page.locator("#nw-review-error")
        lead.select_option("missing_tools")
        expect(start).to_be_disabled()
        expect(page.locator("#nw-convo")).to_be_disabled()
        expect(error).to_contain_text("Lead: The OpenCode relay needs worker tools")
        expect(error.get_by_role("link", name="Configure CLI")).to_have_attribute("href", "#/settings/clis")
        page.locator("#nw-brief").press("Control+Enter")
        lead.select_option("local")
        expect(start).to_be_enabled()
        expect(page.locator("#nw-convo")).to_be_enabled()
        page.locator("#nw-review").check()
        expect(page.locator("#nw-convo")).to_be_disabled()
        errors = [("missing_tools", "worker tools", "Configure CLI"),
                  ("missing_folder", "remote folder", "Edit project directories"),
                  ("missing_model", "provider/model selection", "Edit agent")]
        for aid, detail, editor in errors:
            with self.subTest(agent=aid):
                reviewer.select_option(aid)
                expect(start).to_be_disabled()
                expect(error).to_contain_text("Reviewer:")
                expect(error).to_contain_text(detail)
                expect(error.get_by_role("link", name=editor)).to_be_visible()
                page.locator("#nw-brief").press("Control+Enter")
                expect(page.locator("#dlg-new")).to_be_visible()
        reviewer.select_option("pair")
        expect(page.locator("#nw-reviewer-hint")).to_contain_text("opencode · Build machine (worker-a)")
        expect(page.locator("#nw-reviewer-hint")).to_contain_text("opencode/model")
        expect(page.locator("#nw-reviewer-hint")).to_contain_text("Read-only requested")
        expect(start).to_be_enabled()
        paths = ("/api/tasks", "/api/reviewed-missions", "/api/sessions")
        self.assertEqual([p for _, p in self.posts if p in paths], [])
        run = {"id": "rev1", "workflow_id": "wf1", "status": "running",
               "definition": {"steps": []}, "steps": [], "created_at": STAMP}
        self.api_post["/api/reviewed-missions"] = {"run": run}
        self.api_get["/api/workflow-runs/rev1"] = (200, {"run": run})
        start.click()
        expect(page).to_have_url("https://krino.test/#/workflow-run/rev1")
        self.assertEqual([p for _, p in self.posts if p in paths], ["/api/reviewed-missions"])
        body = self.bodies["/api/reviewed-missions"]
        self.assertEqual({k:v for k,v in body.items() if k != "request_id"}, {
            "brief": "Review this outcome", "workspace": r"C:\w", "agent": "local", "reviewer": "pair"})
        self.assertTrue(body["request_id"])

    def test_new_work_runtime_pills_are_scoped_and_sent_only_at_creation(self):
        self.open()
        self.page.locator("#btn-new").click()
        self.page.locator("#nw-brief").fill("Inspect the release")
        self.page.locator("#nw-more").click()
        self.page.locator("#nw-tool").select_option("agency")
        picker = self.page.locator("#nw-model-mount")
        picker.get_by_label("Model", exact=True).select_option("__custom")
        picker.get_by_label("Model ID", exact=True).fill("literal-model")
        self.page.locator("#nw-perm").select_option("read-only")
        pills = self.page.locator("#new-form [data-runtime-pills]")
        expect(pills).to_contain_text("Agency")
        expect(pills).to_contain_text("literal-model")
        expect(pills).to_contain_text("Read-only")
        self.page.locator("#nw-convo").click()
        expect(self.page.locator("#dlg-new")).not_to_be_visible()
        self.assertEqual(
            self.bodies["/api/sessions"],
            {"prompt": "Inspect the release", "workspace": "C:\\w",
             "agent": "assistant", "tool": "agency", "model": "literal-model",
             "permissions": "read-only"})
        self.open("#/assistant")
        expect(self.page.locator("#sv-composer [data-runtime-pills]")).to_contain_text("CLI")
        message = self.page.locator("#sv-msg")
        message.fill("Use the current session")
        self.send_after_undo_window()
        expect(message).to_have_value("")
        body = self.bodies["/api/assistant/message"].copy()
        self.assertTrue(body.pop("request_id"))
        self.assertEqual(body, {"text": "Use the current session", "session_id": "asst", "undo": True})

    def test_queued_message_controls_send_exact_payloads_and_edit_without_losing_text(self):
        queued = [{"id": "q-1", "text": "First"}, {"id": "q-2", "text": "Second"}]
        self.desk["settings"]["assistant_name"] = "Friday & Co"
        self.api_post["/api/sessions/asst/queue/steer"] = {"ok": True, "interrupted": False}
        self.desk["sessions"][0]["queued_messages"] = queued
        self.open("#/assistant")
        caption = "Waiting for Friday & Co's next step"
        tray = self.page.get_by_role("region", name=caption, exact=True)
        expect(tray).to_be_visible()
        expect(tray.get_by_role("heading", name=caption, exact=True)).to_be_visible()
        expect(tray.locator("[data-queue-id]")).to_have_count(2)
        tray.locator("[data-queue-id='q-2'] button", has_text="Send next").click()
        self.assertEqual(self.bodies["/api/sessions/asst/queue/steer"],
                         {"id": "q-2", "interrupt": False})
        tray.locator("[data-queue-id='q-2'] button", has_text="Interrupt and send").click()
        expect(self.page.locator("#toasts")).to_contain_text("Message promoted; no matching turn was interrupted")
        self.assertEqual(self.bodies["/api/sessions/asst/queue/steer"],
                         {"id": "q-2", "interrupt": True})
        tray.locator("[data-queue-id='q-1'] button", has_text="Edit").click()
        editor = tray.locator("[data-queue-id='q-1'] textarea")
        editor.fill("Changed first")
        editor.fill("Changed first again")
        tray.locator("[data-queue-id='q-1'] button", has_text="Save edit").click()
        self.assertEqual(self.bodies["/api/sessions/asst/queue/edit"],
                         {"id": "q-1", "text": "Changed first again"})
        tray.locator("[data-queue-id='q-2'] button", has_text="Remove").click()
        self.assertEqual(self.bodies["/api/sessions/asst/queue/remove"], {"id": "q-2"})
        expect(tray.locator("[data-queue-id='q-2']")).to_have_count(0)
        self.page.wait_for_timeout(2200)
        expect(tray.locator("[data-queue-id='q-2']")).to_have_count(0)

    def test_stale_queue_keys_refresh_without_replay_or_loss(self):
        self.desk["sessions"][0]["queued_messages"] = [{"id": "gone", "text": "Keep my input"}]
        self.api_errors["/api/sessions/asst/queue/edit"] = (
            409, "MESSAGE_ALREADY_DELIVERED", "The message was delivered before this edit")
        self.open("#/assistant")
        tray = self.page.locator("#sv-queued")
        item = tray.locator("[data-queue-id='gone']")
        item.locator("button", has_text="Edit").click()
        editor = item.locator("textarea")
        editor.fill("Preserve this failed edit")
        item.locator("button", has_text="Save edit").click()
        expect(tray).to_contain_text("already delivered")
        expect(item.locator("textarea")).to_have_value("Preserve this failed edit")
        expect(tray.locator("[data-queue-id='gone']")).to_have_count(1)
        self.assertEqual(self.bodies["/api/sessions/asst/queue/edit"],
                         {"id": "gone", "text": "Preserve this failed edit"})

    def test_rekeyed_queue_edit_stays_visible_but_cannot_retarget(self):
        self.desk["sessions"][0]["queued_messages"] = [{"id": "old-key", "text": "Original"}]
        self.api_errors["/api/sessions/asst/queue/edit"] = (
            409, "MESSAGE_ALREADY_DELIVERED", "The old queue key was delivered")
        self.queue_after_write = [{"id": "new-key", "text": "A different queue item"}]
        self.open("#/assistant")
        tray = self.page.locator("#sv-queued")
        old = tray.locator("[data-queue-id='old-key']")
        old.locator("button", has_text="Edit").click()
        old.locator("textarea").fill("Recover this unsaved wording")
        old.locator("button", has_text="Save edit").click()
        expect(tray.locator("[data-queue-id='new-key']")).to_be_visible()
        orphan = tray.locator("[data-queue-draft='old-key']")
        expect(orphan).to_be_visible()
        expect(orphan.locator("textarea")).to_have_value("Recover this unsaved wording")
        expect(orphan).to_contain_text("old queue item changed or left the tray")
        expect(orphan.locator("button", has_text="Save edit")).to_have_count(0)
        self.assertEqual(self.bodies["/api/sessions/asst/queue/edit"],
                         {"id": "old-key", "text": "Recover this unsaved wording"})

    def test_disappeared_queue_item_keeps_draft_visible_when_tray_empties(self):
        self.desk["sessions"][0]["queued_messages"] = [{"id": "old-key", "text": "Original"}]
        self.api_errors["/api/sessions/asst/queue/edit"] = (
            409, "MESSAGE_ALREADY_DELIVERED", "The old item was delivered")
        self.queue_after_write = []
        self.open("#/assistant")
        tray = self.page.locator("#sv-queued")
        old = tray.locator("[data-queue-id='old-key']")
        old.locator("button", has_text="Edit").click()
        old.locator("textarea").fill("Keep this draft after delivery")
        old.locator("button", has_text="Save edit").click()
        orphan = tray.locator("[data-queue-draft='old-key']")
        expect(tray).to_be_visible()
        expect(tray.locator("[data-queue-id]")).to_have_count(0)
        expect(orphan.locator("textarea")).to_have_value("Keep this draft after delivery")
        self.page.locator("#sv-msg").fill("Already composing")
        orphan.locator("button", has_text="Copy to composer").click()
        expect(self.page.locator("#sv-msg")).to_have_value(
            "Already composing\nKeep this draft after delivery")
        expect(self.page.locator("#sv-msg")).to_be_focused()
        self.assertNotIn("/api/sessions/asst/message", self.bodies)

    def test_revisiting_conversation_restores_its_queue_not_the_previous_session_view(self):
        self.desk["sessions"][0]["queued_messages"] = [{"id": "assistant-q", "text": "Assistant queue"}]
        self.desk["sessions"].append({
            "id": "other", "agent_id": "writer", "status": "idle", "title": "Other",
            "queued_messages": [],
        })
        self.open("#/assistant")
        tray = self.page.locator("#sv-queued")
        expect(tray).to_have_attribute("data-session-id", "asst")
        expect(tray.locator("[data-queue-id='assistant-q']")).to_be_visible()
        self.page.goto("https://krino.test/#/session/other")
        expect(tray).to_have_attribute("data-session-id", "other")
        expect(tray).to_be_hidden()
        self.page.goto("https://krino.test/#/session/asst")
        expect(tray).to_have_attribute("data-session-id", "asst")
        expect(tray.locator("[data-queue-id='assistant-q']")).to_be_visible()

    def test_fresh_desk_queue_wins_over_stale_session_detail(self):
        self.desk["sessions"][0]["queued_messages"] = [
            {"id": "fresh-q", "text": "Actionable now"}]
        self.detail_session_snapshot = {
            **self.desk["sessions"][0],
            "queued_messages": [{"id": "stale-q", "text": "Already delivered"}],
        }
        self.open("#/assistant")
        tray = self.page.locator("#sv-queued")
        expect(tray.locator("[data-queue-id='fresh-q'] button", has_text="Edit")).to_be_visible()
        held = self.held_session_routes.pop()
        held[0].fulfill(json={"session": held[1], "events": [], "output": [], "runs": []})
        expect(tray.locator("[data-queue-id='fresh-q']")).to_be_visible()
        expect(tray.locator("[data-queue-id='stale-q']")).to_have_count(0)

    def test_desk_delivery_removes_consumed_key_even_when_detail_returns_stale_queue(self):
        self.desk["sessions"][0]["queued_messages"] = [
            {"id": "consumed-q", "text": "Waiting for a tool call"}]
        self.detail_session_snapshot = {
            **self.desk["sessions"][0],
            "queued_messages": [{"id": "consumed-q", "text": "Waiting for a tool call"}],
        }
        self.open("#/assistant")
        tray = self.page.locator("#sv-queued")
        expect(tray.locator("[data-queue-id='consumed-q']")).to_be_visible()
        held = self.held_session_routes.pop()
        self.desk["sessions"][0]["queued_messages"] = []
        self.page.evaluate("document.dispatchEvent(new Event('visibilitychange'))")
        expect(tray.locator("[data-queue-id='consumed-q']")).to_have_count(0)
        held[0].fulfill(json={"session": held[1], "events": [], "output": [], "runs": []})
        expect(tray).to_be_hidden()
        expect(tray.locator("[data-queue-id='consumed-q']")).to_have_count(0)

    def test_confirmed_send_refreshes_fresh_queue_without_waiting_for_detail(self):
        self.desk["sessions"][0]["state"] = "running"
        self.desk["sessions"][0]["queued_messages"] = []
        self.detail_session_snapshot = {
            **self.desk["sessions"][0],
            "queued_messages": [],
        }
        self.open("#/assistant")
        tray = self.page.locator("#sv-queued")
        held = self.held_session_routes.pop()
        composer = self.page.locator("#sv-msg")
        composer.fill("Queue this while the turn runs")
        self.desk["sessions"][0]["queued_messages"] = [
            {"id": "new-q", "text": "Queue this while the turn runs"}]
        self.send_after_undo_window()
        expect(composer).to_have_value("")
        expect(tray.locator("[data-queue-id='new-q'] button", has_text="Edit")).to_be_visible()
        held[0].fulfill(json={"session": held[1], "events": [], "output": [], "runs": []})
        expect(tray.locator("[data-queue-id='new-q']")).to_be_visible()

    def test_confirmed_queue_survives_desk_poll_started_before_send(self):
        self.desk["sessions"][0]["state"] = "running"
        self.desk["sessions"][0]["queued_messages"] = []
        self.open("#/assistant")
        tray = self.page.locator("#sv-queued")
        self.hold_desk_once = True
        with self.page.expect_request("**/api/desk"):
            self.page.evaluate("document.dispatchEvent(new Event('visibilitychange'))")
        for _ in range(50):
            if self.held_desk_routes:
                break
            self.page.wait_for_timeout(10)
        stale_desk = self.held_desk_routes.pop()
        composer = self.page.locator("#sv-msg")
        composer.fill("Do not let an old poll hide this")
        self.desk["sessions"][0]["queued_messages"] = [
            {"id": "protected-q", "text": "Do not let an old poll hide this"}]
        self.send_after_undo_window()
        expect(tray.locator("[data-queue-id='protected-q']")).to_be_visible()
        stale_desk[0].fulfill(json=stale_desk[1])
        expect(tray.locator("[data-queue-id='protected-q']")).to_be_visible()

    def test_full_queue_rejection_keeps_unsent_composer_text(self):
        self.api_errors["/api/assistant/message"] = (
            409, "QUEUE_FULL", "Twenty messages are already queued")
        self.open("#/assistant")
        composer = self.page.locator("#sv-msg")
        composer.fill("Do not lose this follow-up")
        self.send_after_undo_window()
        expect(composer).to_have_value("Do not lose this follow-up")
        expect(self.page.locator("[data-composer-error='sv-msg']")).to_contain_text("20 current queued messages")

    def test_home_opens_the_separate_real_assistant_without_creating_it(self):
        self.open()
        expect(self.page.locator("#view-session")).to_be_hidden()
        expect(self.page.locator("#inspector-body")).to_be_hidden()
        expect(self.page.get_by_role("heading", name="What should the team handle?", level=1)).to_be_visible()
        self.page.get_by_role("link", name="Talk to Assistant").click()
        expect(self.page).to_have_url("https://krino.test/#/assistant")
        expect(self.page.locator("#sv-msg")).to_be_visible()
        expect(self.page.locator("#sv-msg")).to_be_focused()
        expect(self.page.locator("#sec-ask")).to_be_hidden()
        expect(self.page.locator("#view-home")).to_be_hidden()
        self.assertEqual(self.page.locator(".sv-timeline").bounding_box()["width"], self.page.locator("#sv-head").bounding_box()["width"])
        writes = [p for p in self.posts if not p[1].endswith("/stream-ticket")]
        self.assertEqual(writes, [], "Viewing Home must not create or message the assistant")

    def test_home_without_assistant_offers_ask_and_stays_read_only(self):
        self.desk["assistant"] = None
        self.desk["sessions"] = []
        self.open()
        self.page.get_by_role("link", name="Talk to Assistant").click()
        expect(self.page.locator("#ask-input")).to_be_visible()
        expect(self.page.locator("#ask-input")).to_be_focused()
        self.assertEqual(self.posts, [])
        self.page.locator("#ask-input").fill("hello")
        self.send_after_undo_window(self.page.locator("#ask-send").click)
        self.page.wait_for_function("true")
        expect(self.page.locator("#ask-input")).to_be_visible()
        self.assertEqual([p for p in self.posts if p[1] == "/api/assistant/message"],
                         [("POST", "/api/assistant/message")])

    def test_home_brief_shares_project_drafts_with_new_mission_and_keeps_chat_separate(self):
        self.desk["agents"].append({"id": "writer", "name": "Writer"})
        self.desk["workspaces"].append({"id": 2, "name": "Second", "path": r"C:\second"})
        self.open("#/")
        page = self.page
        form = page.locator("#home-brief form")
        brief = form.get_by_label("Your brief")
        scope = page.locator("#project-filter")
        scope.select_option(r"C:\w")
        expect(form.get_by_label("Project folder")).to_have_value(r"C:\w")
        expect(form.locator("#nw-project-name")).to_have_text("W")
        expect(form.get_by_label("Lead agent")).to_contain_text("Writer")
        brief.fill("First project outcome")
        page.get_by_role("link", name="Talk to Assistant").click()
        page.locator("#sv-msg").fill("Separate Assistant draft")
        page.locator("#rail-home").click()

        page.locator("#btn-new").click()
        expect(page.locator("#dlg-new").get_by_label("Your brief")).to_have_value("First project outcome")
        page.keyboard.press("Escape")
        expect(brief).to_have_value("First project outcome")
        scope.select_option(r"C:\second")
        expect(brief).to_have_value("")
        brief.fill("Second project outcome")
        scope.select_option(r"C:\w")
        expect(brief).to_have_value("First project outcome")
        page.locator("#rail-assistant").click()
        expect(page.locator("#sv-msg")).to_have_value("Separate Assistant draft")
        self.assertEqual([p for p in self.posts if not p[1].endswith("/stream-ticket")], [])
        page.set_viewport_size({"width": 390, "height": 844})
        self.assertEqual(self.overflow(), 0)

    def test_home_starts_reviewed_mission_through_the_native_form(self):
        self.desk["agents"].extend([{"id": "writer", "name": "Writer"}, {"id": "reader", "name": "Reader"}])
        self.api_post["/api/reviewed-missions"] = {"run": {"id": "r-home"}}
        self.open("#/")
        form = self.page.locator("#home-brief form")
        form.get_by_label("Your brief").fill("Check the report")
        form.get_by_label("Lead agent").select_option("writer")
        form.get_by_label("Independent review").check()
        form.get_by_label("Reviewer").select_option("reader")
        form.locator("#nw-more summary").click()
        form.get_by_label("Done when").fill("Every finding has a source")
        form.get_by_role("button", name="Start mission").click()
        expect(self.page).to_have_url(re.compile(r"#/workflow-run/r-home$"))
        body = self.bodies["/api/reviewed-missions"]
        self.assertTrue(body.pop("request_id"))
        self.assertEqual(body, {"brief": "Check the report", "workspace": r"C:\w",
                                "agent": "writer", "reviewer": "reader", "done_when": "Every finding has a source"})
        self.assertEqual([p for p in self.posts if not p[1].endswith("/stream-ticket")],
                         [("POST", "/api/reviewed-missions")])

    def test_managed_private_workspace_is_a_project_choice_named_by_its_project_never_by_its_folder(self):
        self.desk["workspaces"].append({"id": 7, "name": "Quiet launch", "path": "/data/projects/6f1d", "managed": True})
        self.open("#/")
        options = self.page.locator("#project-filter option").all_text_contents()
        self.assertIn("W", options)
        self.assertIn("Quiet launch", options)
        self.assertNotIn("6f1d", " ".join(options))
        names = self.page.evaluate(
            "async () => { const m = await import('/ui/modules/core.js'); return {all: m.allProjects().map(w => w.name),"
            " pick: m.projectList().map(w => w.name), label: m.wsName('/data/projects/6f1d')}; }")
        self.assertEqual(names["pick"], ["W", "Quiet launch"])
        self.assertEqual(names["all"], ["W", "Quiet launch"])
        self.assertEqual(names["label"], "Quiet launch")

    def test_home_keeps_project_and_board_controls_under_disclosures(self):
        self.open()
        form = self.page.locator("#home-brief form")
        expect(form.get_by_role("button", name="Start mission")).to_be_visible()
        expect(form.get_by_role("button", name="Save as planned")).to_be_hidden()
        folder = form.get_by_label("Project folder")
        expect(folder).to_be_hidden()
        form.locator("#nw-project > summary").click()
        folder.fill(r"C:\other-folder")
        expect(form.locator("#nw-project-label")).to_have_text("other-folder")
        form.get_by_label("Your brief").fill("Prepare a report")
        form.locator("#nw-more > summary").click()
        form.get_by_label("Done when").fill("It includes an evidence link")
        with self.page.expect_response("**/api/tasks"):
            form.get_by_role("button", name="Save as planned").click()
        self.assertEqual({k: self.bodies["/api/tasks"][k] for k in ("workspace", "brief", "done_when", "auto")},
                         {"workspace": r"C:\other-folder", "brief": "Prepare a report",
                          "done_when": "It includes an evidence link", "auto": False})

    def test_home_primary_button_names_the_action_it_performs(self):
        self.open()
        form = self.page.locator("#home-brief form")
        choice = form.locator("#nw-action")
        primary = form.locator("#nw-start")
        expect(primary).to_have_text("Start mission")
        choice.get_by_text("Save as planned").click()
        expect(primary).to_have_text("Save as planned")
        choice.get_by_text("Just a conversation").click()
        expect(primary).to_have_text("Start conversation")
        choice.get_by_text("Start now").click()
        expect(primary).to_have_text("Start mission")

    def test_home_progress_state_stays_on_the_visible_primary_for_every_action(self):
        routes = []
        self.page.route("**/api/tasks", lambda r: routes.append(r))
        self.open("#/")
        form = self.page.locator("#home-brief form")
        form.get_by_label("Your brief").fill("Plan the report")
        primary = form.locator("#nw-start")
        form.locator("#nw-action").get_by_text("Save as planned").click()
        expect(primary).to_have_text("Save as planned")
        primary.click()
        self.wait_for_held_route(routes, "the planned request must be held")
        expect(primary).to_have_class(re.compile("busy"))
        expect(primary).to_be_disabled()
        expect(form.locator("#nw-board")).not_to_have_class(re.compile("busy"))
        routes[0].fulfill(json={"task": {"id": 9, "code": "T-9", "owner_session": None}})
        expect(primary).to_be_enabled()

    def test_home_keeps_a_new_brief_typed_while_the_previous_mission_starts(self):
        self.desk["agents"].append({"id": "writer", "name": "Writer"})
        routes = []
        self.page.route("**/api/tasks", lambda r: routes.append(r))
        self.open("#/")
        form = self.page.locator("#home-brief form")
        brief = form.get_by_label("Your brief")
        brief.fill("First outcome")
        form.get_by_label("Lead agent").select_option("writer")
        with self.page.expect_request("**/api/tasks") as receipt:
            form.get_by_role("button", name="Start mission").click()
        self.assertEqual(receipt.value.post_data_json,
                         {"brief": "First outcome", "workspace": r"C:\w", "auto": True, "agent": "writer"})
        brief.fill("Next outcome")
        routes[0].fulfill(json={"task": {"id": 9, "code": "T-9", "owner_session": "started"}})
        expect(form.get_by_role("button", name="Start mission")).to_be_enabled()
        expect(brief).to_have_value("Next outcome")
        self.page.reload()
        expect(brief).to_have_value("Next outcome")

    def wait_for_held_route(self, held, what):
        for _ in range(100):
            if held:
                break
            self.page.wait_for_timeout(20)
        self.assertEqual(len(held), 1, what)

    def two_project_home(self):
        self.desk["agents"].extend([{"id": "writer", "name": "Writer", "role": "Writes"},
                                    {"id": "reader", "name": "Reader", "role": "Reviews"}])
        self.desk["workspaces"].append({"id": 2, "name": "Second", "path": r"C:\second"})
        self.open("#/")
        self.page.locator("#project-filter").select_option(r"C:\w")
        return self.page.locator("#home-brief form")

    def test_home_delayed_start_for_project_a_keeps_project_b_draft_intact_on_success(self):
        held = []
        self.page.route("**/api/tasks", lambda r: held.append(r))
        form = self.two_project_home()
        page = self.page
        scope = page.locator("#project-filter")
        brief = form.get_by_label("Your brief")
        brief.fill("First project outcome @wr")
        page.locator("[data-composer-picker='nw-brief'] [role=option][data-kind='agent'][data-id='writer']").click()
        expect(brief).to_have_value("First project outcome @Writer ")
        form.get_by_label("Lead agent").select_option("writer")
        with page.expect_request("**/api/tasks") as receipt:
            form.get_by_role("button", name="Start mission").click()
        submitted = receipt.value.post_data_json
        self.assertEqual(submitted["workspace"], r"C:\w")
        self.assertEqual(submitted["agent"], "writer")
        self.assertTrue(submitted["brief"].startswith("First project outcome @Writer"))
        self.assertIn('agent:writer "Writer"', submitted["brief"])
        self.assertTrue(submitted["auto"])
        self.wait_for_held_route(held, "one start request must be held before switching project")
        expect(form.get_by_role("button", name="Start mission")).to_be_disabled()
        scope.select_option(r"C:\second")
        expect(brief).to_have_value("")
        expect(form.get_by_label("Project folder")).to_have_value(r"C:\second")
        expect(page.locator("[data-composer-refs='nw-brief'] > *")).to_have_count(0)
        brief.fill("Second project outcome @wr")
        page.locator("[data-composer-picker='nw-brief'] [role=option][data-kind='agent'][data-id='writer']").click()
        expect(page.locator("[data-composer-refs='nw-brief'] [data-kind='agent'][data-id='writer']")).to_be_visible()
        held[0].fulfill(json={"task": {"id": 9, "code": "T-9", "owner_session": "started"}})
        expect(form.get_by_role("button", name="Start mission")).to_be_enabled()
        expect(brief).to_have_value("Second project outcome @Writer ")
        expect(form.get_by_label("Project folder")).to_have_value(r"C:\second")
        expect(page.locator("[data-composer-refs='nw-brief'] [data-kind='agent'][data-id='writer']")).to_be_visible()
        expect(page.locator("[data-composer-error='nw-brief']")).to_be_hidden()
        key_a = "krino.compose.v2:" + quote(r"C:\w", safe="")
        key_b = "krino.compose.v2:" + quote(r"C:\second", safe="")
        expect(page).to_have_url("https://krino.test/#/")
        self.assertEqual(page.evaluate("Object.keys(localStorage).filter((k) => k.startsWith('krino.compose.v2')).sort()"),
                         [key_b])
        self.assertEqual(page.evaluate("(k) => JSON.parse(localStorage.getItem(k)).brief", key_b),
                         "Second project outcome @Writer ")
        self.assertEqual(page.evaluate("(k) => JSON.parse(localStorage.getItem(k)).workspace", key_b), r"C:\second")
        refs_b = "composer-refs:new-work:" + quote(r"C:\second", safe="")
        refs_a = "composer-refs:new-work:" + quote(r"C:\w", safe="")
        page.wait_for_function("""([a, b]) => {
            const drafts = JSON.parse(localStorage.getItem('krino.drafts.v1') || '{}');
            return drafts[b] && !drafts[a];
        }""", arg=[refs_a, refs_b])
        page.reload()
        expect(page.locator("#conn")).to_have_attribute("data-state", "live")
        form = page.locator("#home-brief form")
        brief = form.get_by_label("Your brief")
        expect(form.get_by_label("Project folder")).to_have_value(r"C:\second")
        expect(brief).to_have_value("Second project outcome @Writer ")
        expect(page.locator("[data-composer-refs='nw-brief'] [data-kind='agent'][data-id='writer']")).to_be_visible()
        page.locator("#project-filter").select_option(r"C:\w")
        expect(brief).to_have_value("")
        expect(page.locator("[data-composer-refs='nw-brief'] > *")).to_have_count(0)
        self.assertIsNone(page.evaluate("(k) => localStorage.getItem(k)", key_a))

    def test_home_delayed_start_for_project_a_keeps_project_b_draft_intact_on_failure(self):
        held = []
        self.page.route("**/api/tasks", lambda r: held.append(r))
        form = self.two_project_home()
        page = self.page
        scope = page.locator("#project-filter")
        brief = form.get_by_label("Your brief")
        brief.fill("First project outcome")
        form.get_by_label("Lead agent").select_option("writer")
        with page.expect_request("**/api/tasks") as receipt:
            form.get_by_role("button", name="Start mission").click()
        self.assertEqual(receipt.value.post_data_json,
                         {"brief": "First project outcome", "workspace": r"C:\w", "auto": True, "agent": "writer"})
        self.wait_for_held_route(held, "one start request must be held before switching project")
        scope.select_option(r"C:\second")
        expect(brief).to_have_value("")
        brief.fill("Second project outcome")
        held[0].fulfill(status=503, json={"error": {"code": "BUSY", "message": "The start service is busy"}})
        expect(form.get_by_role("button", name="Start mission")).to_be_enabled()
        expect(brief).to_have_value("Second project outcome")
        expect(form.get_by_label("Project folder")).to_have_value(r"C:\second")
        expect(page.locator("[data-composer-error='nw-brief']")).to_be_hidden()
        expect(form).not_to_contain_text("The start service is busy")
        expect(page.locator("#toasts")).to_contain_text("The start service is busy")
        key_a = "krino.compose.v2:" + quote(r"C:\w", safe="")
        key_b = "krino.compose.v2:" + quote(r"C:\second", safe="")
        self.assertEqual(set(page.evaluate("Object.keys(localStorage).filter((k) => k.startsWith('krino.compose.v2'))")),
                         {key_a, key_b}, "failure must keep both project drafts")
        self.assertEqual(page.evaluate("(k) => JSON.parse(localStorage.getItem(k)).brief", key_a), "First project outcome")
        self.assertEqual(page.evaluate("(k) => JSON.parse(localStorage.getItem(k)).brief", key_b), "Second project outcome")
        scope.select_option(r"C:\w")
        expect(brief).to_have_value("First project outcome")
        expect(form.get_by_label("Project folder")).to_have_value(r"C:\w")

    def test_delayed_reviewed_start_for_project_a_never_redirects_or_clears_project_b_retry(self):
        form = self.two_project_home()
        page = self.page
        scope = page.locator("#project-filter")
        brief = form.get_by_label("Your brief")
        path = "/api/reviewed-missions"
        self.api_errors[path] = (503, "BUSY", "Try again")
        scope.select_option(r"C:\second")
        brief.fill("Second reviewed mission")
        form.get_by_label("Lead agent").select_option("writer")
        form.get_by_label("Independent review").check()
        form.get_by_label("Reviewer").select_option("reader")
        form.get_by_role("button", name="Start mission").click()
        expect(form.get_by_role("button", name="Start mission")).to_be_enabled()
        retry = self.bodies[path]["request_id"]
        self.assertEqual({k: v for k, v in self.bodies[path].items() if k != "request_id"},
                         {"brief": "Second reviewed mission", "workspace": r"C:\second",
                          "agent": "writer", "reviewer": "reader"})
        held = []
        def hold(route):
            held.append(route)
        page.route(f"**{path}", hold)
        scope.select_option(r"C:\w")
        brief.fill("First reviewed mission")
        form.get_by_label("Lead agent").select_option("writer")
        form.get_by_label("Independent review").check()
        form.get_by_label("Reviewer").select_option("reader")
        form.get_by_role("button", name="Start mission").click()
        self.wait_for_held_route(held, "one reviewed start must be held before switching project")
        self.assertEqual(held[0].request.post_data_json["brief"], "First reviewed mission")
        scope.select_option(r"C:\second")
        expect(brief).to_have_value("Second reviewed mission")
        expect(form.get_by_label("Independent review")).to_be_checked()
        expect(form.get_by_label("Reviewer")).to_have_value("reader")
        held[0].fulfill(json={"run": {"id": "r-a"}})
        expect(form.get_by_role("button", name="Start mission")).to_be_enabled()
        expect(page).to_have_url("https://krino.test/#/")
        expect(brief).to_have_value("Second reviewed mission")
        expect(form.get_by_label("Independent review")).to_be_checked()
        expect(form.get_by_label("Reviewer")).to_have_value("reader")
        key_b = "krino.compose.v2:" + quote(r"C:\second", safe="")
        self.assertEqual(page.evaluate("(k) => JSON.parse(localStorage.getItem(k)).reviewRetry.id", key_b), retry)
        page.unroute(f"**{path}", hold)
        del self.api_errors[path]
        run = {"id": "r-b", "workflow_id": "wf1", "status": "running",
               "definition": {"steps": []}, "steps": [], "created_at": STAMP}
        self.api_post[path] = {"run": run}
        self.api_get["/api/workflow-runs/r-b"] = (200, {"run": run})
        form.get_by_role("button", name="Start mission").click()
        expect(page).to_have_url("https://krino.test/#/workflow-run/r-b")
        self.assertEqual(self.bodies[path]["request_id"], retry)
        self.assertEqual(self.bodies[path]["brief"], "Second reviewed mission")
        self.assertEqual([p for _, p in self.posts if not p.endswith("/stream-ticket")], [path, path])

    def test_delayed_reviewed_start_does_not_leave_assistant_in_another_project(self):
        held = []
        page = self.page
        path = "**/api/reviewed-missions"
        page.route(path, lambda r: held.append(r))
        form = self.two_project_home()
        scope = page.locator("#project-filter")
        brief = form.get_by_label("Your brief")
        scope.select_option(r"C:\second")
        brief.fill("Second project mission draft")
        scope.select_option(r"C:\w")
        brief.fill("First reviewed mission")
        form.get_by_label("Lead agent").select_option("writer")
        form.get_by_label("Independent review").check()
        form.get_by_label("Reviewer").select_option("reader")
        with page.expect_request(path) as request:
            form.get_by_role("button", name="Start mission").click()
        self.assertEqual(request.value.post_data_json["workspace"], r"C:\w")
        self.wait_for_held_route(held, "hold project A's reviewed start")

        scope.select_option(r"C:\second")
        page.get_by_role("link", name="Talk to Assistant").click()
        chat = page.locator("#sv-msg")
        expect(chat).to_be_visible()
        chat.fill("Unsent Assistant message")
        held[0].fulfill(json={"run": {"id": "project-a-run"}})

        expect(page.locator("#toasts")).to_contain_text("Review workflow started")
        expect(page).to_have_url("https://krino.test/#/assistant")
        expect(scope).to_have_value(r"C:\second")
        expect(chat).to_have_value("Unsent Assistant message")
        page.locator("#rail-home").click()
        expect(brief).to_have_value("Second project mission draft")
        scope.select_option(r"C:\w")
        expect(brief).to_have_value("")
        page.locator("#rail-assistant").click()
        expect(chat).to_have_value("Unsent Assistant message")

    def test_inspector_collapses_and_remembers(self):
        self.open()
        toggle = self.page.locator("#inspector-toggle")
        expect(self.page.locator("#inspector-body")).to_be_hidden()
        toggle.click()
        expect(self.page.locator("#inspector-body")).to_be_visible()
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        expect(self.page.locator("#inspector-body")).to_be_visible()
        toggle.click()
        expect(self.page.locator("#inspector-body")).to_be_hidden()

    def test_inbox_groups_items_and_locks_only_the_blocked_accept(self):
        self.open("#/inbox")
        groups = self.page.locator("#needs-list > .need-group")
        expect(groups).to_have_count(1)
        expect(groups.first).to_contain_text("Needs you")
        expect(groups.first.locator(".need-checklist li")).to_have_count(2)
        blocked = self.page.locator("#needs-list [id^='lock-']")
        expect(blocked).to_have_count(1)
        expect(blocked.first).to_contain_text("still unanswered")
        locked = self.page.locator("#needs-list .need-group .need-review button:has-text('Accept')")
        expect(locked).to_be_disabled()
        free = self.page.locator("#needs-list > .need-review button:has-text('Accept')")
        expect(free).to_have_count(1)
        expect(free).to_be_enabled()

    MEASURE = """(el) => {
        const parse = (c) => c.match(/[\\d.]+/g).map(Number);
        const lum = ([r, g, b]) => [r, g, b].map((v) => { v /= 255;
            return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; })
            .reduce((s, v, i) => s + v * [0.2126, 0.7152, 0.0722][i], 0);
        let bg = [255, 255, 255];
        const chain = [];
        for (let n = el; n; n = n.parentElement) chain.unshift(getComputedStyle(n).backgroundColor);
        for (const c of chain) {
            const p = parse(c); const a = p.length > 3 ? p[3] : 1;
            if (a > 0) bg = [0, 1, 2].map((i) => p[i] * a + bg[i] * (1 - a));
        }
        const fg = parse(getComputedStyle(el).color);
        const [hi, lo] = [lum(fg), lum(bg)].sort((x, y) => y - x);
        return (hi + 0.05) / (lo + 0.05);
    }"""

    def settle(self):
        """Colours are measured only once every CSS transition has finished: a scheme switch,
        hover or focus starts .12s colour transitions and mid-flight values are not the design."""
        self.page.wait_for_function(
            "() => document.getAnimations().every((a) => a.playState !== 'running' && a.playState !== 'pending')")

    def test_enabled_inbox_buttons_meet_aa_contrast_in_both_schemes(self):
        for scheme in ("light", "dark"):
            self.page.emulate_media(color_scheme=scheme)
            self.open("#/inbox")
            buttons = self.page.locator("#needs-list .need-review .decision-row > .btn:enabled, #needs-list .need-review .decision-row summary.btn")
            self.assertGreater(buttons.count(), 0)
            names = set()
            for i in range(buttons.count()):
                button = buttons.nth(i)
                names.add("primary" if "btn-primary" in (button.get_attribute("class") or "") else "secondary")
                for state in ("rest", "hover", "focus"):
                    self.page.mouse.move(0, 0)
                    self.page.evaluate("document.activeElement && document.activeElement.blur()")
                    if state == "hover":
                        button.hover()
                    elif state == "focus":
                        button.focus()
                    self.settle()
                    ratio = button.evaluate(self.MEASURE)
                    self.assertGreaterEqual(
                        ratio, 4.5, f"{scheme} {state} '{button.inner_text()}' contrast {ratio:.2f}")
            self.assertEqual(names, {"primary", "secondary"})

    def test_selected_choice_indicator_is_visible_in_both_schemes(self):
        for scheme in ("light", "dark"):
            self.page.emulate_media(color_scheme=scheme)
            self.open("#/inbox")
            self.page.locator("#needs-list .need-questions label.choice").first.click()
            self.settle()
            ratios = self.page.evaluate("""() => {
                const parse = (c) => c.match(/[\\d.]+/g).map(Number);
                const lum = ([r, g, b]) => [r, g, b].map((v) => { v /= 255;
                    return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; })
                    .reduce((s, v, i) => s + v * [0.2126, 0.7152, 0.0722][i], 0);
                const ratio = (a, b) => { const [hi, lo] = [lum(a), lum(b)].sort((x, y) => y - x); return (hi + 0.05) / (lo + 0.05); };
                const choice = document.querySelector('#needs-list .need-questions .choice:has(input:checked)');
                const style = getComputedStyle(choice);
                let outer = null;
                for (let n = choice.parentElement; n && !outer; n = n.parentElement) {
                    const p = parse(getComputedStyle(n).backgroundColor);
                    if (p.length < 4 || p[3] === 1) outer = p.slice(0, 3);
                }
                const border = parse(style.borderTopColor).slice(0, 3);
                return { inside: ratio(border, parse(style.backgroundColor).slice(0, 3)), outside: ratio(border, outer) };
            }""")
            self.assertGreaterEqual(ratios["outside"], 3, f"{scheme} selected border vs surroundings {ratios}")
            self.assertGreaterEqual(ratios["inside"], 3, f"{scheme} selected border vs its fill {ratios}")

    def test_accept_unlocks_when_the_blocker_clears(self):
        self.open("#/inbox")
        locked = self.page.locator("#needs-list .need-group .need-review button:has-text('Accept')")
        expect(locked).to_be_disabled()
        self.blocked["accept_blocked_by"] = []
        self.page.evaluate("window.dispatchEvent(new Event('focus'))")
        self.page.wait_for_function(
            "() => ![...document.querySelectorAll('#needs-list .need-review button')]"
            ".some((b) => /Accept/.test(b.textContent) && b.disabled)", timeout=15000)

    def accept(self, root, code):
        return self.page.locator(f"{root} .need-review[aria-label='Review {code}'] button:has-text('Accept')")

    def test_every_actionable_view_locks_accept_from_the_grouped_projection(self):
        for fragment, root in (("#/assistant", "#sv-needs"), ("#/session/asst", "#sv-needs"), ("#/inbox", "#needs-list")):
            with self.subTest(fragment=fragment):
                self.open(fragment)
                expect(self.accept(root, "T-7")).to_be_disabled()
                expect(self.page.locator(f"{root} [id^='lock-']")).to_have_count(1)
                expect(self.page.locator(f"{root} [id^='lock-']")).to_contain_text("still unanswered")
                expect(self.accept(root, "T-8")).to_be_enabled()

    def answer_flow(self, fragment, root):
        self.blocked.update(outcome="partial", partial_tasks=["T-9"], result="Root summary body",
                            partial_reports=[{"code": "T-9", "title": "Nine", "result": "Child **disclosed** body"}])
        self.desk["needs_you"][1] = flat(self.blocked)
        self.open(fragment)
        expect(self.accept(root, "T-7")).to_be_disabled()
        self.page.locator(f"{root} .need-questions label.choice").click()
        self.page.locator(f"{root} .need-questions button:has-text('Send answers')").click()
        expect(self.accept(root, "T-7")).to_be_enabled(timeout=10000)
        review = self.page.locator(f"{root} .need-review[aria-label='Review T-7']")
        expect(review).to_contain_text("Root summary body")
        expect(review).to_contain_text("T-9 Nine")
        expect(review.locator("strong")).to_have_text("disclosed")
        self.assertEqual(self.bodies["/api/questions/s1/answers"]["answers"],
                         [{"question_id": "a", "kind": "choice", "choice_id": "x"}])
        expect(self.page.locator(f"{root} [id^='lock-']")).to_have_count(0)
        expect(self.accept(root, "T-8")).to_be_enabled()

    def test_answering_in_assistant_posts_and_unlocks_the_review(self):
        self.answer_flow("#/assistant", "#sv-needs")

    def test_answering_in_the_session_view_posts_and_unlocks_the_review(self):
        self.answer_flow("#/session/asst", "#sv-needs")

    def test_answering_in_the_inbox_posts_and_unlocks_the_review(self):
        self.answer_flow("#/inbox", "#needs-list")

    def test_stale_flat_review_never_inherits_another_decisions_blockers(self):
        # The flat card is a newer review of the same mission than the grouped projection knows.
        self.desk["needs_you"] = [flat({**self.blocked, "review_identity": "wf-7-newer"}), flat(self.free)]
        for fragment, root in (("#/assistant", "#sv-needs"), ("#/session/asst", "#sv-needs")):
            with self.subTest(fragment=fragment):
                self.open(fragment)
                expect(self.accept(root, "T-7")).to_be_enabled()
                expect(self.page.locator(f"{root} [id^='lock-']")).to_have_count(0)

    def test_a_blocker_without_text_still_explains_the_lock(self):
        self.blocked["accept_blocked_by"] = [{"kind": "unfinished_work", "id": "x"}]
        self.open("#/assistant")
        expect(self.accept("#sv-needs", "T-7")).to_be_disabled()
        note = self.page.locator("#sv-needs [id^='lock-']")
        expect(note).to_contain_text("still open")

    def test_partial_review_keeps_its_lock_and_partial_marker(self):
        self.blocked["outcome"] = "partial"
        self.blocked["partial_tasks"] = ["T-9"]
        self.blocked["partial_reports"] = [{"code": "T-9", "title": "Nine", "result": "Child **disclosed** body"}]
        self.blocked["result"] = "Root summary body"
        self.desk["needs_you"][1] = flat(self.blocked)
        self.open("#/inbox")
        card = self.page.locator("#needs-list .need-review[aria-label='Review T-7']")
        expect(card).to_contain_text("Partial")
        expect(card).to_contain_text("T-9 Nine")
        expect(card).to_contain_text("Root summary body")
        expect(card.locator("strong")).to_have_text("disclosed")
        expect(card).to_contain_text("Child disclosed body")
        expect(self.accept("#needs-list", "T-7")).to_be_disabled()

    def test_legacy_needs_still_render_when_grouped_needs_is_absent(self):
        del self.desk["grouped_needs"]
        self.desk["needs_you"] = [self.question, self.blocked, flat(self.free)]
        self.open("#/inbox")
        expect(self.page.locator("#needs-list .need-review")).to_have_count(2)
        expect(self.page.locator("#needs-list [id^='lock-']")).to_have_count(1)

    def access_requests(self):
        """Distinct actual request scopes, including a request without a session."""
        self.desk["workspaces"][0]["name"] = "Project Alpha"
        self.desk["workspaces"].append({"id": 2, "name": "Project Beta", "path": "/tmp/beta"})
        self.desk["agents"].extend([{"id": "agent-a", "name": "Riley"}, {"id": "agent-b", "name": "Morgan"}])
        folder = {"kind": "approval", "id": "a", "approval_id": "a", "decision_id": "a1",
                  "agent_id": "agent-a", "agent_name": "Riley", "workspace_id": 1, "task_id": 7,
                  "scope_kind": "dir_access", "target": "/tmp/fixtures", "reason": "Read and update test fixtures",
                  "created_at": STAMP}
        action = {"kind": "approval", "id": "b", "approval_id": "b", "decision_id": "b1",
                  "agent_id": "agent-b", "agent_name": "Morgan", "workspace_id": 2,
                  "scope_kind": "git_push", "target": "origin staging", "reason": "Share the reviewed patch",
                  "created_at": STAMP}
        self.set_access_needs(folder, action)
        return folder, action

    def set_access_needs(self, *items):
        self.desk["needs_you"] = list(items)
        self.desk["grouped_needs"] = [
            {"group_id": f"fixture:{i}", "items": [item], "checklist": []} for i, item in enumerate(items)]

    def refresh_needs(self, predicate):
        self.page.evaluate("async () => { window.__core = await import('/ui/modules/core.js'); __core.pollSoon(); }")
        self.page.wait_for_function(predicate)

    def test_access_inbox_scopes_each_decision_and_retains_partial_or_failure(self):
        self.access_requests()
        self.open("#/inbox")
        inbox = self.page.locator("#needs-list")
        a = inbox.get_by_role("article", name="Folder access request")
        b = inbox.get_by_role("article", name="Action approval request")
        for card, texts in ((a, ["Riley", "Project Alpha", "/tmp/fixtures",
                                 "Read and update test fixtures", "read and change files"]),
                            (b, ["Morgan", "Project Beta", "origin staging", "Share the reviewed patch"])):
            for visible in texts:
                expect(card).to_contain_text(visible)
        expect(a.get_by_label("Allow for").locator("option")).to_have_text(
            ["This turn", "1 hour", "This mission", "Always in this project"])
        expect(b.get_by_label("Allow for").locator("option")).to_have_text(["This turn", "1 hour"])
        a.get_by_label("Allow for").select_option("single_run")
        a.get_by_role("button", name="Approve", exact=True).click()
        expect(a).to_contain_text("Decision recorded.")
        self.assertEqual(self.posts, [("POST", "/api/approvals/a/decision")])
        self.assertEqual(self.bodies["/api/approvals/a/decision"],
                         {"decision_id": "a1", "action": "approve", "duration": "single_run"})
        b.get_by_role("button", name="Deny…", exact=True).click()
        b.get_by_label("Denial note").fill("Keep these changes local")
        b.get_by_role("button", name="Deny", exact=True).click()
        expect(b).to_contain_text("Decision recorded.")
        decisions = [("POST", "/api/approvals/a/decision"), ("POST", "/api/approvals/b/decision")]
        self.assertEqual(self.posts, decisions)
        self.assertEqual(self.bodies["/api/approvals/b/decision"],
                         {"decision_id": "b1", "action": "deny", "note": "Keep these changes local"})

        # Subsequent states returned by the API, not invented frontend results.
        # Neither state may silently send more work or grant access.
        self.set_access_needs({**review(8), "outcome": "partial",
                               "result": "Patch prepared locally. Push was denied; remote checks not run."},
                              {"kind": "stalled", "session_id": "asst", "reason": "failed",
                               "detail": "Required folder unavailable; cannot run checks.", "created_at": STAMP})
        self.refresh_needs("() => __core.desk().needs_you?.[0]?.outcome === 'partial'")
        expect(inbox.locator(".need-approval")).to_have_count(0)
        partial = inbox.locator(".need-review")
        expect(partial.locator(".badge")).to_contain_text("Partial")
        expect(partial).to_contain_text("Push was denied; remote checks not run.")
        stopped = inbox.locator(".need-stalled")
        expect(stopped).to_contain_text("Couldn’t finish")
        expect(stopped).to_contain_text("Required folder unavailable; cannot run checks.")
        expect(stopped.get_by_role("button", name="Retry", exact=True)).to_be_visible()
        self.assertEqual(self.posts, decisions)

    def test_replaced_access_request_cannot_submit_old_choice(self):
        folder, _ = self.access_requests()
        self.set_access_needs(folder)
        self.open("#/inbox")
        card = self.page.locator("#needs-list .need-approval")
        card.get_by_role("button", name="Deny…", exact=True).click()
        card.get_by_label("Denial note").fill("Previous request only")
        self.set_access_needs({**folder, "decision_id": "a2", "reason": "Changed request"})
        self.refresh_needs("() => __core.desk().needs_you?.[0]?.decision_id === 'a2'")
        card.get_by_label("Denial note").press("Control+Enter")
        expect(card).to_contain_text("Changed request")
        expect(card.get_by_label("Denial note")).to_have_count(0)
        self.assertEqual(self.posts, [])
        card.get_by_role("button", name="Approve", exact=True).click()
        expect(card).to_contain_text("Decision recorded.")
        self.assertEqual(self.posts, [("POST", "/api/approvals/a/decision")])
        self.assertEqual(self.bodies["/api/approvals/a/decision"],
                         {"decision_id": "a2", "action": "approve", "duration": "single_run"})

    def test_expired_access_request_cannot_be_approved(self):
        folder, _ = self.access_requests()
        self.set_access_needs({**folder, "expires_at": 1})
        self.open("#/inbox")
        card = self.page.locator("#needs-list .need-approval")
        expect(card).to_contain_text("This request has expired")
        expect(card.get_by_role("button", name="Approve", exact=True)).to_have_count(0)
        expect(card.get_by_label("Allow for")).to_have_count(0)
        self.assertEqual(self.posts, [])

    def test_working_now_shows_running_steps_without_a_poll(self):
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "running",
                                        "steps": [{"step_key": "build", "status": "working"}]}]
        self.open_activity()
        text = self.page.evaluate("() => document.querySelector('#insp-working').textContent")
        self.assertIn("build", text)

    def scope_to_w(self):
        self.desk["workspaces"].append({"id": 2, "name": "Other", "path": "C:\\other"})
        self.desk["tasks"].append({"id": 12, "code": "T-12", "title": "Twelve", "status": "review", "workspace": "C:\\other"})
        self.desk["tasks"].append({"id": 11, "code": "T-11", "title": "Eleven", "status": "review", "workspace": "C:\\other"})
        elsewhere = review(11)
        self.question["task_id"] = 12
        self.desk["needs_you"].append(flat(elsewhere))
        self.desk["grouped_needs"].append({"group_id": "task:11", "kind": "mission", "task_id": 11, "code": "T-11",
                                           "title": "Eleven", "session_ids": ["asst"], "items": [elsewhere], "checklist": []})
        self.open("#/")
        self.page.locator("#project-filter").select_option("C:\\w")

    def test_project_scope_never_shows_another_items_checklist(self):
        self.scope_to_w()
        self.open_activity()
        steps = self.page.locator("#insp-needs .insp-item:has(.insp-title:has-text('T-7')) .insp-steps li")
        expect(steps).to_have_text(["Result Review Seven"])
        expect(self.page.locator("#insp-needs")).not_to_contain_text("T-11")
        self.page.goto("https://krino.test/#/inbox")
        expect(self.page.locator("#needs-list")).not_to_contain_text("Answer: Which one?")
        expect(self.page.locator("#needs-list")).not_to_contain_text("T-11")

    def test_quick_jump_reveals_the_chosen_item(self):
        self.api_get["/api/projects/1"] = (200, {
            "project": self.desk["workspaces"][0], "missions": self.desk["tasks"],
            "channel": [], "messages": [], "memory": [], "routines": [], "standing_queues": [],
        })
        self.desk["workflows"].append({"id": "wf2", "name": "Second flow", "revision": 1, "definition": {"steps": []}})
        self.open()
        self.page.keyboard.press("Control+k")
        self.page.locator("#palette-input").fill("T-8")
        self.page.keyboard.press("Enter")
        expect(self.page.locator("#dlg-task")).to_be_visible()
        expect(self.page.locator("#dlg-task")).to_contain_text("T-8")
        self.page.keyboard.press("Escape")
        self.page.keyboard.press("Control+k")
        self.page.locator("#palette-input").fill("Second flow")
        self.page.keyboard.press("Enter")
        expect(self.page.locator("#workflows-list > [data-key='wf2']")).to_be_focused()
        self.page.keyboard.press("Control+k")
        self.page.locator("#palette-input").fill("W")
        self.page.locator("#palette-list [role=option]:has-text('Projects')").first.click()
        self.assertRegex(self.page.url, r"#/projects/1$")
        expect(self.page.locator("#project-head").get_by_role("heading", name="W", exact=True)).to_be_visible()

    def test_quick_jump_to_a_workflow_does_not_pull_navigation_back(self):
        self.open()
        self.page.keyboard.press("Control+k")
        self.page.locator("#palette-input").fill("Ship it")
        self.page.evaluate("""() => {
            document.querySelector('#palette-list [role=option]').click();
            location.hash = '#/inbox';
        }""")
        self.page.wait_for_timeout(300)
        self.assertRegex(self.page.url, r"#/inbox$")

    def test_operator_selects_claude_for_one_text_task(self):
        cfg = {"protocol": "claude-print-v1", "executable": "C:\\fixtures\\claude.exe", "model": "fixture-model", "secret_env": None}
        self.desk["settings"]["generic_harness"] = cfg
        path = "/api/harnesses/generic/text"
        self.api_post[path] = {"text": "fixture answer", "exit_code": 0}
        self.open("#/missions")
        self.page.get_by_text("One-time Claude text task", exact=True).click()
        expect(self.page.locator("#claude-disclosure")).to_contain_text("fixture-model")
        self.page.get_by_label("Text to send").fill("Summarize this note")
        self.page.get_by_role("button", name="Send only this text to Claude").click()
        expect(self.page.locator("#generic-result")).to_have_text("fixture answer")
        self.assertEqual(self.bodies[path], {"text": "Summarize this note", "selection": cfg})

    def test_settings_harnesses_and_tiers(self):
        self.api_get["/api/settings"] = (200, {"max_agents": 2, "model_tiers": {"fast": "tiny"},
            "server_harness": {"protocol": "opencode-health-v1", "url": "http://127.0.0.1:7777"}})
        self.api_post["/api/harnesses/server/test"] = {"connected": True, "ready": True, "can_execute": False}
        self.open("#/settings/models")
        expect(self.page.get_by_label("Fast", exact=True)).to_have_value("tiny")
        self.page.get_by_label("Frontier", exact=True).fill("large")
        self.page.locator("#form-models").get_by_role("button", name="Save").click()
        self.page.wait_for_timeout(100)
        self.assertEqual(self.bodies["/api/settings"], {"model_tiers": {"fast": "tiny", "workhorse": None, "frontier": "large"}})
        self.page.locator("#st-clis").click()
        dialog = self.page.locator("#form-clis")
        dialog.get_by_role("button", name="Test connection").click()
        expect(self.page.locator("#harness-status")).to_contain_text("execution unavailable")
        dialog.get_by_label("Claude executable", exact=True).fill(r"C:\fixtures\claude.exe")
        dialog.get_by_label("Claude model ID", exact=True).fill("fixture-model")
        dialog.get_by_label("Supply the dedicated KRINO_CLAUDE_API_KEY to Claude").check()
        dialog.get_by_label("Use KRINO_OPENCODE_PASSWORD for HTTP Basic authentication").check()
        dialog.get_by_label("Basic username", exact=True).fill("local")
        dialog.get_by_role("button", name="Save").click()
        self.page.wait_for_timeout(100)
        self.assertEqual(self.bodies["/api/harnesses/server/test"], {})
        self.assertNotIn("model_tiers", self.bodies["/api/settings"])
        self.assertEqual(self.bodies["/api/settings"]["generic_harness"], {
            "protocol":"claude-print-v1", "executable":r"C:\fixtures\claude.exe", "model":"fixture-model",
            "secret_env":"KRINO_CLAUDE_API_KEY"})
        self.assertEqual(self.bodies["/api/settings"]["server_harness"], {
            "protocol":"opencode-server-v1", "url":"http://127.0.0.1:7777",
            "secret_env":"KRINO_OPENCODE_PASSWORD", "username":"local"})

    def test_settings_link_opens_a_page_and_leaving_returns_to_the_route(self):
        self.open("#/inbox")
        link = self.page.locator("#rail a.rail-link", has_text="Settings")
        link.click()
        expect(self.page.locator("#view-settings")).to_be_visible()
        self.assertRegex(self.page.url, r"#/settings$")
        self.page.locator("#rail a.rail-link", has_text="Inbox").click()
        expect(self.page.locator("#view-settings")).not_to_be_visible()
        link.click()
        expect(self.page.locator("#view-settings")).to_be_visible()

    def test_palette_shortcut_is_command_on_mac_and_control_elsewhere(self):
        self.context.add_init_script("Object.defineProperty(navigator, 'platform', {get: () => 'MacIntel'})")
        self.open("#/assistant")
        self.page.locator("#sv-msg").focus()
        self.page.keyboard.press("Control+k")
        expect(self.page.locator("#palette")).not_to_be_visible()
        self.page.keyboard.press("Meta+k")
        expect(self.page.locator("#palette")).to_be_visible()

    def test_reduced_motion_removes_transitions_that_exist_otherwise(self):
        longest = ("() => Math.max(0, ...[...document.querySelectorAll('#topbar *, #rail *, #inspector *, .btn')]"
                   ".flatMap((e) => getComputedStyle(e).transitionDuration.split(',').map((d) => parseFloat(d) * (d.includes('ms') ? 1 : 1000))))")
        self.page.emulate_media(reduced_motion="no-preference")
        self.open()
        self.assertGreater(self.page.evaluate(longest), 10, "fixture must have real transitions to remove")
        self.page.emulate_media(reduced_motion="reduce")
        self.assertLess(self.page.evaluate(longest), 0.01)

    def test_no_horizontal_overflow_at_target_widths(self):
        for width, height in ((1440, 900), (1024, 768), (390, 844)):
            self.page.set_viewport_size({"width": width, "height": height})
            for fragment in ("#/", "#/assistant", "#/inbox", "#/missions"):
                self.open(fragment)
                self.assertLessEqual(self.overflow(), 0, f"{fragment} overflows at {width}px")
            if width > 1040:
                expect(self.page.locator("#rail-home")).to_be_visible()
            else:
                expect(self.page.locator("#rail-home")).to_be_hidden()
            expect(self.page.locator("#btn-jump")).to_be_visible()

    def test_touch_targets_and_reduced_motion_on_narrow_screens(self):
        self.page.emulate_media(reduced_motion="reduce")
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.open()
        self.page.locator("#btn-menu").click()
        box = self.page.locator("#rail a.rail-link").first.bounding_box()
        self.assertGreaterEqual(box["height"], 44)

    def test_playground_breakpoints_and_drawer_focus(self):
        self.open()
        page = self.page
        rail = page.locator("#rail")
        menu = page.locator("#btn-menu")
        self.assertEqual(rail.bounding_box()["width"], 224)
        for width, stacked in ((1041, False), (1040, False), (801, False), (800, True), (390, True), (320, True)):
            page.set_viewport_size({"width": width, "height": 844})
            brief = page.locator(".brief-card").bounding_box()
            team = page.locator("#nw-lead").bounding_box()
            self.assertEqual(team["y"] > brief["y"], stacked)
            self.assertEqual(self.overflow(), 0, width)
            if width <= 1040:
                expect(rail).to_be_hidden()
                expect(menu).to_be_visible()
            else:
                expect(rail).to_be_visible()
                expect(menu).to_be_hidden()
        menu.click()
        expect(menu).to_have_attribute("aria-expanded", "true")
        expect(page.locator("#rail-close")).to_be_focused()
        self.assertTrue(page.locator("#main").evaluate("(e) => e.inert"))
        page.keyboard.press("Escape")
        expect(menu).to_be_focused()
        expect(rail).to_be_hidden()
        menu.click()
        page.locator("#rail-inbox").click()
        expect(page).to_have_url("https://krino.test/#/inbox")
        expect(rail).to_be_hidden()
        self.assertFalse(page.locator("#main").evaluate("(e) => e.inert"))

    def graph_run(self):
        definition = {"steps": [
            {"key": "build", "kind": "script", "command": "cargo", "args": ["test"], "timeout_seconds": 30,
             "depends_on": [], "routes": {"ok": ["spec"]}, "default_route": []},
            {"key": "spec", "kind": "mission", "agent": "assistant", "title": "Write", "brief": "b",
             "done_when": "d", "model": "tier:fast", "stance": "careful", "extra_addons": ["a1"],
             "depends_on": ["build"], "routes": {}, "default_route": []},
            {"key": "review", "kind": "gate", "prompt": "Ship?", "depends_on": ["spec"],
             "send_back_targets": ["spec"]}]}
        receipt = {"exit_code": None, "timed_out": True, "stdout": "partial output", "stderr": "", "output": "partial output"}
        steps = [
            {"id": 1, "step_key": "build", "kind": "script", "attempt": 1, "status": "waiting_for_cleanup",
             "script_receipt": receipt, "route": "ok",
             "refs": [{"kind": "file", "label": "report", "value": "out/report.md"},
                      {"kind": "url", "label": "docs", "value": "https://example.test/x"}]},
            {"id": 2, "step_key": "spec", "kind": "mission", "attempt": 1, "status": "done", "task_id": 7},
            {"id": 3, "step_key": "spec", "kind": "mission", "attempt": 2, "status": "running", "task_id": 7,
             "telemetry": {"attempt": 2, "reworks": 1, "tool_calls_recorded": 3, "agent_runs": 2, "model": "m1"}},
            {"id": 4, "step_key": "review", "kind": "gate", "attempt": 1, "status": "gate"}]
        run = {"id": "r1", "workflow_id": "wf1", "status": "running", "workspace": "C:\\w", "definition_revision": 1,
               "created_at": STAMP, "run_number": 1, "definition": definition, "steps": steps,
               "telemetry": {"attempts": 4, "reworks": 1, "tool_calls_recorded": 3, "agent_runs": 2}}
        self.api_get["/api/workflow-runs/r1"] = (200, {"run": run})
        self.api_post["/api/workflows/wf1/preview-step"] = {"preview": {
            "sections": ["skills", "flags"], "skills": ["base-skill", "overlay-skill"], "flags": ["--x"],
            "resolved_model": "gpt-fast", "permissions": "guarded"}}
        return run

    def posts_except_preview(self):
        return [p for p in self.posts if not p[1].endswith("/preview-step")]

    def test_workflow_dag_is_a_deterministic_keyboard_svg_that_selects_without_acting(self):
        self.graph_run()
        for width, height in ((1440, 900), (1024, 768), (390, 844)):
            self.page.set_viewport_size({"width": width, "height": height})
            self.open("#/workflow-run/r1")
            nodes = self.page.locator("#workflow-run-detail svg.dag g.dag-node")
            expect(nodes).to_have_count(3)
            self.assertEqual(self.overflow(), 0, f"document scrolls sideways at {width}px")
            self.assertEqual(self.page.evaluate("document.documentElement.scrollHeight - document.documentElement.clientHeight") >= 0, True)
        first = [self.page.locator("g.dag-node").nth(i).bounding_box() for i in range(3)]
        self.open("#/workflow-run/r1")
        again = [self.page.locator("g.dag-node").nth(i).bounding_box() for i in range(3)]
        self.assertEqual(first, again, "layout must be deterministic")
        node = lambda key: self.page.locator(f"g.dag-node[data-step-key='{key}']")
        expect(node("build")).to_contain_text("waiting for cleanup")
        expect(node("spec")).to_contain_text("attempt 2")
        expect(node("spec")).to_contain_text("tier:fast")
        expect(self.page.locator("path.dag-edge.route")).to_have_count(1)
        expect(self.page.locator("path.dag-edge.send-back")).to_have_count(1)
        self.assertEqual(self.page.evaluate(
            "getComputedStyle(document.querySelector('path.dag-edge.send-back')).strokeDasharray") != "none", True)
        self.assertEqual(self.page.evaluate(
            "getComputedStyle(document.querySelector('path.dag-edge.route')).strokeDasharray"), "none")
        self.assertEqual(self.page.locator(".dag-scroll").evaluate("e => getComputedStyle(e).overflowX"), "auto")
        node("build").focus()
        self.page.keyboard.press("ArrowRight")
        expect(node("spec")).to_be_focused()
        self.page.keyboard.press("Enter")
        expect(node("spec")).to_have_attribute("aria-pressed", "true")
        inspector = self.page.locator(".step-inspector")
        expect(inspector).to_contain_text("Run r1 · executed definition revision 1")
        expect(inspector).to_contain_text("spec")
        expect(inspector).to_contain_text("Definition preview")
        expect(inspector).to_contain_text("overlay-skill")
        self.assertEqual(self.posts_except_preview(), [], "selecting a node must not act")

    def test_step_inspector_reports_only_recorded_telemetry_and_script_state(self):
        self.graph_run()
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='spec']").click()
        inspector = self.page.locator(".step-inspector")
        expect(inspector).to_contain_text("Reworks: 1")
        expect(inspector).to_contain_text("Tool calls recorded: 3")
        expect(inspector).to_contain_text("Attempt 1")
        expect(inspector).to_contain_text("Attempt 2")
        expect(inspector).not_to_contain_text("oken")
        self.page.locator("g.dag-node[data-step-key='build']").click()
        expect(inspector).to_contain_text("waiting_for_cleanup")
        expect(inspector).to_contain_text("Timed out")
        expect(inspector).to_contain_text("partial output")
        self.assertEqual(self.posts_except_preview(), [])

    def local_proof(self, data, index=0):
        return {"index": index, "size_bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}

    def watch_local_reads(self):
        """Records every request and counts reads of a chosen file's bytes, in the isolated page."""
        self.requests = []
        self.choosers = []
        self.page.on("request", lambda r: self.requests.append((r.method, r.url, r.post_data)))
        self.page.on("filechooser", lambda c: self.choosers.append(c))
        self.page.add_init_script(
            "window.__reads = 0; for (const m of ['arrayBuffer', 'text', 'stream']) { const o = Blob.prototype[m];"
            " Blob.prototype[m] = function (...a) { window.__reads++; return o.apply(this, a); }; }"
            " const fr = FileReader.prototype.readAsArrayBuffer; FileReader.prototype.readAsArrayBuffer ="
            " function (...a) { window.__reads++; return fr.apply(this, a); };")

    def choose_local(self, button, name, data):
        with self.page.expect_file_chooser() as chooser:
            button.click()
        chooser.value.set_files({"name": name, "mimeType": "text/plain", "buffer": data})

    def settled_spec(self, data, value="out/report.md"):
        run = self.graph_run()
        run["steps"][2]["status"] = "done"
        run["steps"][2]["refs"] = [{"kind": "file", "label": "report", "value": value},
                                   {"kind": "url", "label": "docs", "value": "https://example.test/x"}]
        run["steps"][2]["ref_preview"] = self.local_proof(data)
        return run

    def open_spec(self):
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='spec']").click()
        return self.page.locator(".step-inspector .step-refs li").nth(0)

    def test_matching_local_copy_previews_as_text_and_nothing_is_sent(self):
        data = b"<img src=x onerror=\"window.__pwned=1\"><script>window.__pwned=1</script>\n\xc3\xa9"
        self.settled_spec(data)
        self.watch_local_reads()
        ref = self.open_spec()
        stored = self.page.evaluate("localStorage.length + sessionStorage.length")
        expect(ref).to_contain_text("Preview a matching local copy; nothing is sent.")
        expect(self.page.locator(".step-inspector .step-refs li").nth(1).get_by_role("button")).to_have_count(0)
        self.assertEqual((len(self.choosers), self.page.evaluate("window.__reads")), (0, 0), "selection alone opens no picker and reads nothing")
        self.choose_local(ref.get_by_role("button", name="Choose a local file to preview"), "report.md", data)
        box = self.page.locator(".step-inspector .ref-preview")
        expect(box.locator("pre")).to_have_text(data.decode("utf-8"))
        self.assertIsNone(self.page.evaluate("window.__pwned"))
        self.assertEqual(self.page.locator(".step-inspector .ref-preview script, .step-inspector .ref-preview img").count(), 0)
        self.assertEqual(self.page.evaluate("window.__reads"), 1)
        self.assertEqual([r for r in self.requests if "/refs/" in r[1] or (r[2] and ("pwned" in r[2] or "onerror" in r[2]))], [])
        self.assertEqual(self.posts_except_preview(), [])
        self.assertEqual(self.page.evaluate("localStorage.length + sessionStorage.length"), stored, "nothing new is stored")

    def test_local_copy_is_refused_unless_name_length_and_digest_match_before_or_after_reading(self):
        data = b"reported bytes\n"
        self.settled_spec(data)
        self.watch_local_reads()
        ref = self.open_spec()
        button = ref.get_by_role("button", name="Choose a local file to preview")
        alert = self.page.locator(".step-inspector .step-refs [role=alert]")
        shown = self.page.locator(".step-inspector .ref-preview")
        reads = lambda: self.page.evaluate("window.__reads")
        self.choose_local(button, "other.md", data)
        expect(alert).to_contain_text("report.md")
        self.assertEqual(reads(), 0, "a different leaf name is refused without reading")
        self.choose_local(button, "report.md", data + b"x")
        expect(alert).to_contain_text("length")
        self.assertEqual(reads(), 0, "a different length is refused without reading")
        self.choose_local(button, "report.md", b"other  bytes!\n"[:len(data)].ljust(len(data), b"."))
        expect(alert).to_contain_text("does not match")
        self.assertEqual(reads(), 1)
        expect(shown).to_have_count(0)
        self.choose_local(button, "report.md", data)
        expect(shown.locator("pre")).to_have_text("reported bytes\n")
        expect(alert).to_have_count(0)

    def test_local_copy_over_the_cap_or_not_utf8_is_refused(self):
        big = b"a" * (64 * 1024 + 1)
        self.settled_spec(big)
        self.watch_local_reads()
        ref = self.open_spec()
        self.choose_local(ref.get_by_role("button", name="Choose a local file to preview"), "report.md", big)
        expect(self.page.locator(".step-inspector [role=alert]")).to_contain_text("64 KiB")
        self.assertEqual(self.page.evaluate("window.__reads"), 0, "the cap is checked before reading")

    def test_local_copy_that_is_not_utf8_is_refused(self):
        binary = b"\xff\xfe\x00bad"
        self.settled_spec(binary)
        ref = self.open_spec()
        self.choose_local(ref.get_by_role("button", name="Choose a local file to preview"), "report.md", binary)
        expect(self.page.locator(".step-inspector [role=alert]")).to_contain_text("UTF-8")
        expect(self.page.locator(".step-inspector .ref-preview")).to_have_count(0)

    def test_local_preview_is_discarded_when_the_selection_or_attempt_changes(self):
        data = b"first copy"
        run = self.settled_spec(data)
        self.watch_local_reads()
        ref = self.open_spec()
        self.choose_local(ref.get_by_role("button", name="Choose a local file to preview"), "report.md", data)
        expect(self.page.locator(".step-inspector .ref-preview")).to_contain_text("first copy")
        self.page.locator("g.dag-node[data-step-key='build']").click()
        self.page.locator("g.dag-node[data-step-key='spec']").click()
        expect(self.page.locator(".step-inspector .ref-preview")).to_have_count(0)
        self.assertEqual(len(self.choosers), 1, "no picker reopened by navigation")

    def test_local_preview_forgets_changed_proof_ref_and_superseded_attempt(self):
        data = b"sample"
        run = self.settled_spec(data)
        step = run["steps"][2]
        button = self.open_spec().get_by_role("button")
        shown = self.page.locator(".step-inspector .ref-preview")
        refresh = lambda: self.page.evaluate("async () => (await import('/ui/modules/views.js')).loadWorkflowRun('r1')")
        for field, replacement in [("ref_preview", self.local_proof(b"second")),
                                   ("ref_preview", {**step["ref_preview"], "size_bytes": len(data) + 1}),
                                   ("refs", [{**step["refs"][0], "value": "other/report.md"}]),
                                   ("attempt", 3)]:
            self.choose_local(button, "report.md", data)
            expect(shown).to_contain_text("sample")
            original = step[field]
            step[field] = replacement
            refresh()
            expect(shown).to_have_count(0)
            step[field] = original
            refresh()
            expect(shown).to_have_count(0)
        self.choose_local(button, "report.md", data)
        expect(shown).to_contain_text("sample")
        run["steps"].append({"id": 5, "step_key": "spec", "kind": "mission", "attempt": 3, "status": "running"})
        refresh()
        expect(button).to_have_count(0)
        run["steps"].pop()
        refresh()
        expect(button).to_have_count(1)
        expect(shown).to_have_count(0)

    def test_late_local_preview_read_does_not_restore_discarded_text(self):
        data = b"sample"
        step = self.settled_spec(data)["steps"][2]
        ref = self.open_spec()
        self.page.evaluate("""() => {
            const read = Blob.prototype.arrayBuffer;
            Blob.prototype.arrayBuffer = async function () {
                await new Promise(resolve => { window.finishRead = resolve; });
                return read.call(this);
            };
        }""")
        self.choose_local(ref.get_by_role("button"), "report.md", data)
        self.page.wait_for_function("typeof finishRead === 'function'")
        step["refs"][0]["value"] = "next/report.md"
        self.page.evaluate("async () => (await import('/ui/modules/views.js')).loadWorkflowRun('r1')")
        expect(ref).to_contain_text("next/report.md")
        self.page.evaluate("finishRead()")
        step["refs"][0]["value"] = "out/report.md"
        self.page.evaluate("async () => (await import('/ui/modules/views.js')).loadWorkflowRun('r1')")
        expect(ref).to_contain_text("out/report.md")
        expect(ref.locator(".ref-preview")).to_have_count(0)

    def hold_preview(self):
        """Holds the next definition preview POST and records every preview request made."""
        held = []
        if not hasattr(self, "preview_calls"):
            self.preview_calls = []
            self.page.on("request", lambda r: self.preview_calls.append(r.url) if r.url.endswith("/preview-step") else None)
        self.page.route("**/api/workflows/wf1/preview-step", lambda route: held.append(route), times=1)
        return held

    def release_preview(self, held, skill):
        payload = {"preview": {**self.api_post["/api/workflows/wf1/preview-step"]["preview"], "skills": [skill]}}
        with self.page.expect_request_finished(lambda req: req.url.endswith("/preview-step")):
            held.pop().fulfill(json=payload)

    def test_late_step_preview_is_not_reused_after_selecting_another_step(self):
        self.graph_run()
        held = self.hold_preview()
        self.open("#/workflow-run/r1")
        node = lambda key: self.page.locator(f"g.dag-node[data-step-key='{key}']")
        inspector = self.page.locator(".step-inspector")
        with self.page.expect_request("**/preview-step"):
            node("spec").click()
        expect(inspector).to_contain_text("Loading definition preview")
        node("build").click()
        expect(inspector).to_contain_text("Script definition")
        self.release_preview(held, "stale-skill")
        node("spec").click()
        expect(inspector).to_contain_text("overlay-skill")
        expect(inspector).not_to_contain_text("stale-skill")
        self.assertEqual(len(self.preview_calls), 2)

    def test_late_step_preview_does_not_survive_leaving_home_or_hiding_the_panel(self):
        run = self.graph_run()
        self.desk["workflow_runs"] = [run]
        held = self.hold_preview()
        self.open_activity()
        panel = self.page.locator("#insp-working")
        with self.page.expect_request("**/preview-step"):
            panel.locator("button[data-step-key=spec]").click()
        expect(panel).to_contain_text("Loading definition preview")
        self.page.evaluate("location.hash = '#/inbox'")
        expect(self.page.locator("#inspector")).to_be_hidden()
        self.release_preview(held, "stale-skill")
        self.page.evaluate("location.hash = '#/'")
        expect(panel.locator(".step-inspector")).to_contain_text("overlay-skill")
        expect(panel).not_to_contain_text("stale-skill")
        self.assertEqual(len(self.preview_calls), 2)
        held = self.hold_preview()
        self.page.evaluate("location.hash = '#/workflows'")
        self.page.evaluate("location.hash = '#/'")
        self.page.wait_for_function("() => document.querySelector('#insp-working')?.textContent.includes('Loading definition preview')")
        self.page.locator("#inspector-toggle").click()
        self.release_preview(held, "stale-tab-skill")
        self.page.locator("#inspector-toggle").click()
        expect(panel.locator(".step-inspector")).to_contain_text("overlay-skill")
        expect(panel).not_to_contain_text("stale-tab-skill")
        self.assertEqual(len(self.preview_calls), 4)

    def gate_need(self, decision="d1"):
        return {"kind": "workflow_gate", "run_id": "r1", "workflow_id": "wf1", "step_key": "review", "attempt": 1,
                "decision_id": decision, "prompt": "Ship?", "send_back_targets": ["build", "spec"], "upstream": []}

    def test_returning_to_a_run_shares_its_read_while_another_run_is_pending(self):
        run = self.graph_run()
        held = {"run-a": [], "run-b": []}
        self.page.route("**/api/workflow-runs/run-a", lambda r: held["run-a"].append(r))
        self.page.route("**/api/workflow-runs/run-b", lambda r: held["run-b"].append(r))
        self.open()
        detail = self.page.locator("#workflow-run-detail")
        for key in ("run-a", "run-b", "run-a"):
            self.page.evaluate("""key => new Promise(resolve => {
                window.addEventListener('hashchange', () => resolve(), {once: true});
                location.hash = '#/workflow-run/' + key;
            })""", key)
            expect(detail).to_be_visible()
            expect(detail).to_contain_text("Loading")
        with self.page.expect_request_finished(lambda r: r.url.endswith("/run-b")):
            held["run-b"][0].fulfill(json={"run": {**run, "id": "run-b", "run_number": 19}})
        expect(detail).to_contain_text("Loading")
        self.assertEqual({key: len(reads) for key, reads in held.items()}, {"run-a": 1, "run-b": 1})
        held["run-a"][0].fulfill(json={"run": {**run, "id": "run-a", "run_number": 18}})
        expect(detail.get_by_role("heading", level=1)).to_be_visible()
        expect(detail.get_by_role("heading", level=1)).to_contain_text("Run 18")
        expect(detail).to_contain_text("run-a")

    def test_run_scope_change_starts_a_new_read_and_detaches_the_old_subscriber(self):
        run = self.graph_run()
        held = []
        self.page.route("**/api/workflow-runs/r1", lambda r: held.append(r), times=1)
        self.open("#/workflow-run/r1")
        detail = self.page.locator("#workflow-run-detail")
        expect(detail).to_contain_text("Loading")
        self.page.locator("#project-filter").select_option("C:\\w")
        expect(detail).to_contain_text("Ship it")
        with self.page.expect_request_finished(lambda r: r.url.endswith("/workflow-runs/r1")):
            held.pop().fulfill(json={"run": {**run, "workflow_id": "old-scope"}})
        expect(detail).to_contain_text("wf1")
        expect(detail).not_to_contain_text("old-scope")

    def test_home_reconnect_reloads_preview_without_adopting_pending_reply(self):
        self.desk["workflow_runs"] = [self.graph_run()]
        held = self.hold_preview()
        self.open_activity()
        panel = self.page.locator("#insp-working")
        with self.page.expect_request("**/preview-step"):
            panel.locator("button[data-step-key=spec]").click()
        expect(panel).to_contain_text("Loading definition preview")
        self.page.route("**/api/desk", lambda r: r.fulfill(status=401, json={}), times=1)
        self.page.evaluate("async () => (await import('/ui/modules/core.js')).poll()")
        expect(self.page.locator("#view-auth")).to_be_visible()
        expect(panel.locator(".step-inspector")).to_have_count(0)
        self.page.evaluate("location.hash = 'token=' + 'fixture-next'")
        expect(panel).to_contain_text("overlay-skill")
        self.release_preview(held, "old-skill")
        expect(panel).to_contain_text("overlay-skill")
        expect(panel).not_to_contain_text("old-skill")
        self.assertEqual(len(self.preview_calls), 2)

    def test_replaced_connection_ignores_old_read_failure(self):
        self.desk["workflow_runs"] = [self.graph_run()]
        held = self.hold_preview()
        self.open_activity()
        panel = self.page.locator("#insp-working")
        with self.page.expect_request("**/preview-step"):
            panel.locator("button[data-step-key=spec]").click()
        expect(panel).to_contain_text("Loading definition preview")
        self.page.evaluate("location.hash = 'token=' + 'fixture-next'")
        expect(panel).to_contain_text("overlay-skill")
        with self.page.expect_request_finished(lambda r: r.url.endswith("/preview-step")):
            held.pop().fulfill(status=401, json={})
        expect(panel).to_be_visible()
        expect(panel).to_contain_text("overlay-skill")
        self.hold_desk_once = True
        with self.page.expect_request("**/api/desk"):
            self.page.evaluate("async () => { const core = await import('/ui/modules/core.js'); window.oldPoll = core.poll(); }")
        self.api_post["/api/workflows/wf1/preview-step"]["preview"]["skills"] = ["replacement-skill"]
        self.page.evaluate("location.hash = 'token=' + 'fixture-last'")
        expect(panel).to_contain_text("replacement-skill")
        old_route, snapshot = self.held_desk_routes.pop()
        old_route.fulfill(json={**snapshot, "workflow_runs": []})
        self.page.evaluate("window.oldPoll")
        expect(panel).to_contain_text("replacement-skill")
        expect(panel).not_to_contain_text("overlay-skill")

    def test_run_gate_keeps_feedback_while_inspecting_its_upstream_step(self):
        run = self.graph_run()
        run["steps"][0]["status"] = "skipped"
        current = self.gate_need()
        current["upstream"] = [{"step_key": "spec", "output_summary": "Evidence <b>as text</b>"},
                               {"step_key": "missing", "output_summary": "No matching node"}]
        self.desk["needs_you"] = [dict(self.gate_need("foreign"), run_id="other"), current]
        self.open("#/workflow-run/r1")
        detail = self.page.locator("#workflow-run-detail")
        # The previous spec attempt is done, but the current one is running.
        expect(detail).to_contain_text("0 of 3 steps done · 1 skipped")
        expect(detail.locator(".need-workflow-gate")).to_have_count(1)
        gate = detail.locator(".run-workbench .need-workflow-gate")
        expect(gate).to_contain_text("Evidence <b>as text</b>")
        expect(gate.get_by_role("button", name="Inspect step missing")).to_have_count(0)
        gate.get_by_label("Feedback note").fill("Add sources")
        gate.get_by_role("button", name="Inspect step spec").click()
        expect(detail.locator(".step-inspector")).to_contain_text("overlay-skill")
        expect(gate.get_by_label("Feedback note")).to_have_value("Add sources")
        self.assertEqual(self.posts_except_preview(), [])
        gate.get_by_role("button", name="Send back…", exact=True).click()
        gate.get_by_label("Send back to").select_option("spec")
        gate.get_by_role("button", name="Send back", exact=True).click()
        expect(gate).to_contain_text("Decision recorded")
        self.assertEqual(self.bodies["/api/workflow-runs/r1/gates/review"],
                         {"decision_id": "d1", "action": "send_back", "target_step": "spec", "note": "Add sources"})

    def test_discarding_a_stale_local_preview_keeps_the_gate_draft_target_and_focus(self):
        data = b"sample"
        run = self.settled_spec(data)
        step = run["steps"][2]
        self.desk["needs_you"] = [self.gate_need()]
        ref = self.open_spec()
        shown = self.page.locator(".step-inspector .ref-preview")
        self.choose_local(ref.get_by_role("button"), "report.md", data)
        expect(shown).to_contain_text("sample")
        gate = self.page.locator("#workflow-run-detail .need-workflow-gate")
        gate.get_by_role("button", name="Send back…", exact=True).click()
        target = gate.get_by_label("Send back to")
        note = gate.get_by_label("Feedback note")
        target.select_option("spec")
        note.fill("tighten the spec")
        refresh = lambda: self.page.evaluate("async () => (await import('/ui/modules/views.js')).loadWorkflowRun('r1')")
        step["ref_preview"] = self.local_proof(b"second")
        refresh()
        expect(shown).to_have_count(0)
        expect(ref.get_by_role("button")).to_have_count(0)
        expect(target).to_have_value("spec")
        expect(note).to_have_value("tighten the spec")
        expect(note).to_be_focused()
        step["ref_preview"] = self.local_proof(data)
        refresh()
        expect(ref.get_by_role("button")).to_have_count(0)
        self.page.evaluate("document.activeElement.blur()")
        expect(ref.get_by_role("button")).to_be_visible()
        expect(shown).to_have_count(0)
        run["telemetry"]["reworks"] = 7
        refresh()
        expect(self.page.locator("#workflow-run-detail")).to_contain_text("7 reworks")
        expect(target).to_have_value("spec")
        expect(note).to_have_value("tighten the spec")
        gate.get_by_role("button", name="Send back", exact=True).click()
        expect(gate).to_contain_text("Decision recorded")
        self.assertEqual(self.bodies["/api/workflow-runs/r1/gates/review"],
                         {"decision_id": "d1", "action": "send_back", "target_step": "spec", "note": "tighten the spec"})

    def test_a_replaced_gate_decision_is_never_submitted_from_the_old_form(self):
        self.graph_run()
        self.desk["needs_you"] = [self.gate_need("d1")]
        self.open("#/workflow-run/r1")
        gate = self.page.locator("#workflow-run-detail .need-workflow-gate")
        gate.get_by_role("button", name="Send back…", exact=True).click()
        gate.get_by_label("Send back to").select_option("spec")
        gate.get_by_label("Feedback note").fill("old note")
        self.desk["needs_you"] = [self.gate_need("d2")]
        self.page.evaluate("async () => { window.__core = await import('/ui/modules/core.js'); __core.pollSoon(); }")
        self.page.wait_for_function("() => __core.desk().needs_you?.[0]?.decision_id === 'd2'")
        gate.get_by_role("button", name="Send back", exact=True).click()
        self.page.wait_for_timeout(300)
        self.assertNotIn("/api/workflow-runs/r1/gates/review", self.bodies, "the replaced decision must not be submitted")
        expect(gate.get_by_label("Send back to")).to_have_count(0)
        expect(gate.get_by_label("Feedback note")).to_have_value("")
        gate.get_by_role("button", name="Send back…", exact=True).click()
        gate.get_by_label("Send back to").select_option("spec")
        gate.get_by_role("button", name="Send back", exact=True).click()
        expect(gate).to_contain_text("Decision recorded")
        self.assertEqual(self.bodies["/api/workflow-runs/r1/gates/review"],
                         {"decision_id": "d2", "action": "send_back", "target_step": "spec"})

    def reviewed_run(self):
        run = self.graph_run()
        self.desk["agents"].extend([{"id": "lead-a", "name": "Riley"}, {"id": "peer-b", "name": "Morgan"}])
        self.desk["workflows"][0]["name"] = "Independent review"
        run.update(request_id="reviewed-mission:v1:fixture", status="gate",
                   inputs={"title": "Quarterly report", "brief": "Prepare the quarterly report",
                           "done_when": "Check every month", "lead": "lead-a", "reviewer": "peer-b"},
                   bindings=[{"role": "lead", "agent_id": "lead-a"}, {"role": "reviewer", "agent_id": "peer-b"}],
                   definition={"version": 2, "steps": [
                       {"key": "lead", "kind": "task", "role": "lead", "depends_on": [], "title": "Quarterly report"},
                       {"key": "review", "kind": "task", "role": "reviewer", "depends_on": ["lead"], "title": "Check report"},
                       {"key": "decision", "kind": "gate", "depends_on": ["review"], "prompt": "Approve?",
                        "send_back_targets": ["lead"], "gate_policy": {"evaluator": "operator", "route_back_to": ["lead"]}}]})
        run["steps"] = [
            {"id": 11, "step_key": "lead", "kind": "task", "generation": 1, "attempt": 3, "status": "done",
             "task_id": 7, "output_summary": "Draft report missing April",
             "refs": [{"kind": "file", "label": "draft", "value": "report-v1.csv"}],
             "telemetry": {"attempt": 3, "reworks": 0, "agent_runs": 1, "tool_calls_recorded": 1,
                           "native_launches": [{"run_id": 701, "session_id": "shared-session", "activation_recorded": True,
                                                "reported_models": ["draft-model"]}]}},
            {"id": 12, "step_key": "review", "kind": "task", "generation": 1, "attempt": 1, "status": "done",
             "task_id": 8, "output_summary": "First finding: add April"},
            {"id": 13, "step_key": "decision", "kind": "gate", "generation": 1, "attempt": 1,
             "status": "cancelled", "note": "Include April", "artifact_id": "artifact-v1", "artifact_version": "1"},
            {"id": 14, "step_key": "lead", "kind": "task", "generation": 2, "attempt": 1, "status": "done",
             "task_id": 9, "output_summary": "Corrected report includes April",
             "refs": [{"kind": "file", "label": "report", "value": "report-v2.csv"}],
             "telemetry": {"attempt": 1, "reworks": 1, "agent_runs": 1, "tool_calls_recorded": 0,
                           "native_launches": [{"run_id": 702, "session_id": "shared-session", "activation_recorded": True,
                                                "reported_models": ["corrected-model"]}]}},
            {"id": 15, "step_key": "review", "kind": "task", "generation": 2, "attempt": 1, "status": "done",
             "task_id": 10, "output_summary": "Second finding: April checked"},
            {"id": 16, "step_key": "decision", "kind": "gate", "generation": 2, "attempt": 1,
             "status": "gate", "decision_id": "decision-2", "artifact_id": "artifact-v2", "artifact_version": "2"}]
        current = dict(self.gate_need("decision-2"), step_key="decision", send_back_targets=["lead"],
                       workspace_id=1, workflow="Independent review",
                       artifact_id="artifact-v2", artifact_version="2", upstream=run["steps"][3:5])
        self.desk["needs_you"] = [current]
        self.desk["grouped_needs"] = [{"group_id": "workflow:r1", "kind": "standalone",
                                      "items": [current], "checklist": []}]
        return run

    def test_accepted_reviewed_mission_omits_unrecorded_runtime(self):
        run = self.reviewed_run()
        run["status"] = "completed"
        run["steps"][-1]["status"] = "done"
        run["steps"][3]["telemetry"]["native_launches"][0].update(activation_recorded=False, tool="copilot")
        self.desk["needs_you"] = self.desk["grouped_needs"] = []
        next(a for a in self.desk["agents"] if a["id"] == "lead-a")["tool"] = "agency"
        self.open("#/workflow-run/r1")

        summary = self.page.locator(".reviewed-mission-summary")
        expect(summary.get_by_text("Result accepted.", exact=True)).to_be_visible()
        lead = summary.locator(".handoff-who").filter(has_text="Riley")
        expect(lead).to_be_visible()
        expect(lead.locator("p")).to_have_count(0)

    def test_reviewed_mission_activity_uses_current_generation_and_keeps_older_reports_read_only(self):
        self.reviewed_run()
        for width in (1440, 390):
            self.page.set_viewport_size({"width": width, "height": 900})
            if width == 1440:
                self.open("#/workflow-run/r1")
            else:
                # Visiting the very same fragment need not reload; that would
                # retain the open send-back form and our click would CLOSE it.
                self.page.reload()
                expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
            detail = self.page.locator("#workflow-run-detail")
            summary = detail.locator(".reviewed-mission-summary")
            expect(summary).to_be_visible()
            expect(detail.get_by_role("heading", name="Quarterly report", level=1)).to_be_visible()
            expect(summary.locator(".reviewed-section > h2")).to_have_text(["Outcome", "Decision", "Deliverables", "Activity"])
            expect(summary.locator(".mission-events > li:first-child")).to_contain_text("Decision requested")
            expect(summary.locator(".reviewed-section").nth(2)).not_to_contain_text("No inspectable file version")
            for shown in ("Corrected report includes April", "Riley", "Morgan",
                          "Your decision is needed", "version 2", "Second finding: April checked"):
                expect(summary).to_contain_text(shown)
            expect(summary.get_by_text("Prepare the quarterly report", exact=True)).not_to_be_visible()
            summary.get_by_text("Mission brief", exact=True).click()
            expect(summary.get_by_text("Prepare the quarterly report", exact=True)).to_be_visible()
            expect(summary.get_by_text("Done when: Check every month", exact=True)).to_be_visible()
            expect(summary.locator(".reviewed-project")).to_contain_text("W")
            old = summary.locator(".mission-events > li").filter(has_text="Lead reported a result").filter(has_text="Revision 1")
            old.get_by_text("Recorded report and references").click()
            for retained in ("Draft report missing April", "report-v1.csv", "No inspectable file version available"):
                expect(old).to_contain_text(retained)
            expect(summary).to_contain_text("Include April")
            expect(summary.get_by_role("button", name="Accept", exact=True)).to_have_count(1)
            fold = detail.locator(".reviewed-run-technical")
            expect(fold.get_by_text(re.compile("Decision artifact artifact-v2"))).not_to_be_visible()
            gate = detail.locator(".need-workflow-gate")
            toggle = gate.get_by_role("button", name="Send back…", exact=True)
            expect(toggle).to_have_attribute("aria-expanded", "false")
            toggle.click()
            expect(toggle).to_have_attribute("aria-expanded", "true")
            gate.get_by_label("Send back to").select_option("lead")
            gate.get_by_label("Feedback note").fill("Keep this exact draft")
            lead = detail.locator("g.dag-node[data-step-key=lead]")
            expect(lead).not_to_be_visible()
            gate.get_by_role("button", name="Inspect lead work").click()
            expect(fold.get_by_text(re.compile("Decision artifact artifact-v2"))).to_be_visible()
            expect(lead).to_contain_text("rev 2 · #1")
            lead.focus()
            lead.press("Enter")
            inspector = detail.locator(".step-inspector")
            expect(inspector).to_contain_text("Corrected report includes April")
            expect(inspector).to_contain_text("report-v2.csv")
            expect(inspector.get_by_role("button", name="Choose a local file to preview")).to_have_count(0)
            previous = inspector.locator(".step-attempts > li").filter(has_text="Revision 1 · Attempt 3")
            previous.get_by_text("Report and native details", exact=True).click()
            expect(previous).to_contain_text("report-v1.csv")
            expect(previous).to_contain_text("Native run 701")
            expect(previous).not_to_contain_text("Native run 702")
            expect(inspector).to_contain_text("Native run 702")
            expect(inspector).to_contain_text("Unavailable (no tool events recorded)")
            expect(gate.get_by_label("Feedback note")).to_have_value("Keep this exact draft")
            expect(gate.get_by_label("Send back to")).to_have_value("lead")
            self.assertEqual(self.posts_except_preview(), [], "reading activity must never decide or retry")
            self.assertEqual(self.overflow(), 0, f"reviewed mission overflows at {width}px")

    def test_reviewed_mission_delayed_prior_run_cannot_relabel_old_result_as_current(self):
        run = self.reviewed_run()
        old = copy.deepcopy(run)
        old["steps"] = old["steps"][:3]
        old["steps"][-1].update(status="gate", decision_id="decision-1", note=None)
        held = []
        self.page.route("**/api/workflow-runs/r1", lambda r: held.append(r))
        with self.page.expect_request("**/api/workflow-runs/r1"):
            self.open("#/workflow-run/r1")
        self.wait_for_held_run_route(held)
        with self.page.expect_request_finished(lambda r: r.url.endswith("/workflow-runs/r1")):
            held.pop(0).fulfill(json={"run": old})
        summary = self.page.locator(".reviewed-mission-summary")
        expect(summary).to_contain_text("Waiting for the current decision to refresh")
        expect(summary).to_contain_text("Last loaded")
        outcome = summary.locator(".reviewed-section", has=self.page.get_by_role("heading", name="Outcome", exact=True))
        expect(outcome).to_contain_text("Corrected report includes April")
        expect(outcome).not_to_contain_text("Draft report missing April")
        expect(summary.get_by_role("button", name="Inspect lead work")).to_have_count(0)
        expect(self.page.locator(".step-inspector")).to_have_count(0)
        # A second fresh read returns the current attempt; the old report can only
        # live in history. No automatic mutation is made while the read is pending.
        if not held:
            # A poll may already have emitted its request event without its
            # interception callback running yet. loadWorkflowRun deduplicates
            # an outstanding read; waiting for a new event would race it.
            self.page.evaluate("async () => { (await import('/ui/modules/views.js')).loadWorkflowRun('r1'); }")
        self.wait_for_held_run_route(held)
        with self.page.expect_request_finished(lambda r: r.url.endswith("/workflow-runs/r1")):
            held.pop(0).fulfill(json={"run": run})
        expect(summary).to_contain_text("Your decision is needed")
        expect(summary.get_by_role("button", name="Inspect lead work")).to_be_visible()
        expect(summary).not_to_contain_text("Last loaded")
        self.assertEqual(self.posts_except_preview(), [])

    def test_reviewed_failed_lead_shows_a_plain_outcome_and_keeps_raw_diagnostics_folded(self):
        run = self.reviewed_run()
        raw = "Step lead failed: T-7 native run 701 exited with code 1; inspect its diagnostic"
        run.update(status="failed", error=raw)
        run["steps"] = [
            {"id": 21, "step_key": "lead", "kind": "task", "generation": 1, "attempt": 1, "status": "failed",
             "task_id": 7, "created_at": STAMP, "completed_at": STAMP,
             "telemetry": {"agent_runs": 1, "native_launches": [{"run_id": 701}]}},
            {"id": 22, "step_key": "review", "kind": "task", "generation": 1, "attempt": 1, "status": "waiting"},
            {"id": 23, "step_key": "decision", "kind": "gate", "generation": 1, "attempt": 1, "status": "waiting"}]
        self.desk["needs_you"] = []
        self.desk["grouped_needs"] = []
        self.open("#/workflow-run/r1")
        detail = self.page.locator("#workflow-run-detail")
        summary = detail.locator(".reviewed-mission-summary")
        outcome = summary.locator(".reviewed-section",
                                  has=self.page.get_by_role("heading", name="Outcome", exact=True))
        expect(outcome).to_contain_text("Lead couldn’t finish")
        expect(outcome).to_contain_text("The lead couldn’t finish. The agent stopped before finishing. Inspect its conversation for what went wrong.")
        expect(outcome).not_to_contain_text("No lead result available yet.")
        expect(outcome).not_to_contain_text("T-7")
        expect(outcome).not_to_contain_text("native run")
        expect(summary.get_by_role("button", name="Accept", exact=True)).to_have_count(0)
        fold = detail.locator(".reviewed-run-technical")
        self.assertFalse(fold.evaluate("(el) => el.open"))
        expect(fold.get_by_text(raw, exact=True)).to_have_count(1)
        expect(fold.get_by_text(raw, exact=True)).not_to_be_visible()
        detail.locator(".reviewed-run-technical > summary").click()
        self.assertTrue(fold.evaluate("(el) => el.open"))
        expect(fold.get_by_text(raw, exact=True)).to_be_visible()
        expect(fold).to_contain_text("Run r1 · workflow wf1")
        lead = detail.locator("g.dag-node[data-step-key=lead]")
        lead.click()
        expect(fold.locator(".step-inspector")).to_contain_text("Step ID 21")
        self.assertEqual(self.overflow(), 0)
        self.assertEqual(self.posts_except_preview(), [])

    def test_reviewed_inbox_keeps_real_report_and_optional_feedback_before_accept(self):
        self.reviewed_run()
        gate = next(n for n in self.desk["needs_you"] if n["kind"] == "workflow_gate")
        self.desk["tasks"].append({"id": 90, "workspace": r"C:\w", "reviewed_mission": {
            "run_id": gate["run_id"], "title": "Quarterly report", "status": "gate"}})
        self.open("#/inbox")
        card = self.page.get_by_role("article", name="Decide on this result")
        expect(card.get_by_role("heading", name="Quarterly report")).to_be_visible()
        expect(card.get_by_role("link", name="Open reviewed mission")).to_have_attribute("href", "#/workflow-run/r1")
        expect(card).to_contain_text("Corrected report includes April")
        expect(card.get_by_label("Feedback note")).to_be_hidden()
        card.get_by_text("Add feedback", exact=True).click()
        card.get_by_label("Feedback note").fill("Keep the verification note")
        with self.page.expect_response("**/api/workflow-runs/r1/gates/decision"):
            card.get_by_role("button", name="Accept", exact=True).click()
        self.assertEqual(self.bodies["/api/workflow-runs/r1/gates/decision"], {
            "decision_id": gate["decision_id"], "action": "approve", "note": "Keep the verification note"})

    def wait_for_held_run_route(self, held):
        # request is emitted before route interception; pump the Playwright
        # dispatcher until the callback owns the actual route, with a hard bound.
        for _ in range(100):
            if held:
                break
            self.page.wait_for_timeout(20)
        self.assertEqual(len(held), 1, "one run read must be held before delivering a response")

    def test_file_refs_without_proof_or_with_historical_metadata_stay_text(self):
        run = self.graph_run()
        run["steps"][2]["status"] = "done"
        run["steps"][2]["refs"] = list(run["steps"][0]["refs"])
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='spec']").click()
        expect(self.page.locator(".step-inspector .step-refs li")).to_have_count(2)
        expect(self.page.get_by_role("button", name="Choose a local file to preview")).to_have_count(0)
        run["steps"][2]["ref_preview"] = {"index": 0, "size_bytes": 99}
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='spec']").click()
        expect(self.page.locator(".step-inspector .step-refs li")).to_have_count(2)
        expect(self.page.get_by_role("button", name="Choose a local file to preview")).to_have_count(0)

    def test_description_edit_preserves_budget_and_literal_arguments(self):
        definition = self.graph_run()["definition"]
        args = ["", "first\nsecond", "\u2603", ""]
        definition["steps"][0]["args"] = args
        definition["max_attempts"] = 1
        wf = {"id": "wf1", "name": "Fixture", "revision": 1, "definition": definition}
        self.desk["workflows"] = [wf]
        self.api_get["/api/workflows/wf1"] = (200, {"workflow": wf})
        self.open("#/workflows")
        self.page.get_by_role("button", name="Edit").first.click()
        dialog = self.page.locator("#workflow-editor")
        dialog.get_by_label("Description").fill("Changed")
        dialog.get_by_role("button", name="Save workflow").click()
        expect(dialog).not_to_be_visible()
        saved = self.bodies["/api/workflows/wf1"]["definition"]
        self.assertEqual((saved.get("max_attempts"), saved["steps"][0]["args"]), (1, args))

    def test_connection_retires_workflow_forms(self):
        self.open("#/workflows")
        self.page.get_by_role("button", name="Start run").click()
        form = self.page.locator("#workflow-start form")
        form.get_by_label("Workspace").fill("neutral folder")
        held = []
        self.page.route("**/api/workflows/wf1/runs", lambda r: held.append(r))
        form.evaluate("f => { window.oldForm = f; }")
        with self.page.expect_request("**/api/workflows/wf1/runs"):
            form.get_by_role("button", name="Start", exact=True).click()
        self.page.evaluate("location.hash = 'token=' + 'next-fixture'")
        expect(self.page.locator("#workflow-start")).to_have_count(0)
        with self.page.expect_request_finished(lambda r: r.url.endswith("/workflows/wf1/runs")):
            held.pop().fulfill(json={"run": {"id": "old-receipt"}})
        self.page.evaluate("oldForm.dispatchEvent(new Event('submit', {cancelable:true}))")
        self.assertEqual(held, [])
        self.assertNotIn("old-receipt", self.page.url)
        self.page.evaluate("location.hash = '/workflows'")
        self.page.get_by_role("button", name="Start run").click()
        expect(self.page.locator("#workflow-start")).not_to_contain_text("Pending request")
        self.page.locator("#workflow-start").get_by_role("button", name="Close").click()
        self.page.locator("#workflow-add").click()
        self.page.locator("#workflow-editor form").evaluate("f => { window.oldEditor = f; }")
        self.page.route("**/api/desk", lambda r: r.fulfill(status=401, json={}))
        self.page.evaluate("async () => (await import('/ui/modules/core.js')).poll()")
        expect(self.page.locator("#view-auth")).to_be_visible()
        expect(self.page.locator("#workflow-editor")).to_have_count(0)
        self.page.evaluate("oldEditor.dispatchEvent(new Event('submit', {cancelable:true}))")
        self.assertNotIn("/api/workflows", self.bodies)

    def test_step_editor_exposes_structured_fields_and_saves_them(self):
        wf = {"id": "wf1", "name": "Ship it", "revision": 3, "description": "",
              "definition": self.graph_run()["definition"]}
        self.desk["workflows"] = [wf]
        self.api_get["/api/workflows/wf1"] = (200, {"workflow": wf, "runs": []})
        self.open("#/workflows")
        self.page.get_by_role("button", name="Edit").first.click()
        dialog = self.page.locator("#workflow-editor")
        mission = dialog.locator("fieldset[data-step-kind='mission']")
        for label in ("Stance", "Extra add-ons", "Model", "Routes", "Default route"):
            expect(mission.get_by_label(label, exact=label == "Model")).to_have_count(1)
        script = dialog.locator("fieldset[data-step-kind='script']")
        for label in ("Command", "Arguments", "Timeout seconds", "Working subfolder"):
            expect(script.get_by_label(label)).to_have_count(1)
        mission.get_by_label("Model", exact=True).select_option("tier:frontier")
        mission.get_by_label("Extra add-ons").fill("a1, a2")
        script.get_by_label("Arguments").fill("[1]")
        dialog.get_by_role("button", name="Save workflow").click()
        expect(dialog.get_by_role("alert")).to_contain_text("JSON array of strings")
        expect(script.get_by_label("Arguments")).to_have_value("[1]")
        script.get_by_label("Arguments").fill(json.dumps(["test", "--lib"]))
        dialog.get_by_label("Maximum attempts").fill("3")
        script.get_by_label("Timeout seconds").fill("45")
        expect(script.get_by_label("Route label").first).to_have_value("ok")
        script.get_by_role("group", name="Steps to run").first.get_by_label("spec", exact=True).check()
        dialog.get_by_role("button", name="Save workflow").click()
        expect(self.page.locator("#toasts")).to_contain_text("Workflow saved")
        saved = self.bodies["/api/workflows/wf1"]["definition"]["steps"]
        self.assertEqual(self.bodies["/api/workflows/wf1"]["definition"]["max_attempts"], 3)
        self.assertEqual(saved[0]["args"], ["test", "--lib"])
        self.assertEqual(saved[0]["timeout_seconds"], 45)
        self.assertEqual(saved[0]["routes"], {"ok": ["spec"]})
        self.assertEqual((saved[1]["model"], saved[1]["extra_addons"], saved[1]["stance"]),
                         ("tier:frontier", ["a1", "a2"], "careful"))
        self.assertEqual(saved[2]["send_back_targets"], ["spec"])

    def test_definitions_page_shows_a_keyboard_dag_with_a_definition_only_inspector(self):
        run = self.graph_run()
        self.desk["workflows"] = [{"id": "wf1", "name": "Ship it", "revision": 3, "description": "", "definition": run["definition"]}]
        self.open("#/workflows")
        card = self.page.locator("#workflows-list article[data-workflow-id='wf1']")
        expect(card.locator("svg.dag g.dag-node")).to_have_count(3)
        node = card.locator("g.dag-node[data-step-key='spec']")
        node.focus()
        self.page.keyboard.press("Enter")
        expect(node).to_have_attribute("aria-pressed", "true")
        expect(node).to_be_focused()
        inspector = card.locator(".step-inspector")
        expect(inspector).to_contain_text("Workflow definition revision 3 · not executed")
        expect(inspector).to_contain_text("Base agent: assistant")
        expect(inspector).to_contain_text("stance careful")
        expect(inspector).to_contain_text("No project selected")
        expect(inspector).not_to_contain_text("Executed attempts")
        self.assertEqual(self.bodies["/api/workflows/wf1/preview-step"], {"step_key": "spec"})
        self.assertEqual(self.posts_except_preview(), [])

    def test_preview_flags_a_revision_that_differs_from_the_executed_one_and_sends_the_run_project(self):
        run = self.graph_run()
        run["workspace_id"] = 5
        self.api_post["/api/workflows/wf1/preview-step"]["preview"].update({"workflow_revision": 4, "project_id": 5})
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='spec']").click()
        inspector = self.page.locator(".step-inspector")
        expect(inspector).to_contain_text("current revision 4; this run executed revision 1")
        expect(inspector).to_contain_text("Composed for this run’s project (id 5)")
        expect(inspector).to_contain_text("Executed attempts")
        self.assertEqual(self.bodies["/api/workflows/wf1/preview-step"], {"step_key": "spec", "project_id": 5})

    def test_receipt_separates_streams_shows_structured_result_and_states_cleanup_honestly(self):
        run = self.graph_run()
        run["steps"][0]["script_receipt"] = {"exit_code": 0, "timed_out": False, "stdout": "o" * 65536, "stderr": "bad thing",
                                              "output": {"summary": "built", "route": "ok", "refs": []}}
        run["steps"][0]["status"] = "done"
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='build']").click()
        inspector = self.page.locator(".step-inspector")
        expect(inspector).to_contain_text("Standard output")
        expect(inspector).to_contain_text("64 KiB capture limit was reached")
        expect(inspector).to_contain_text("Standard error")
        expect(inspector.locator(".step-output").nth(1)).to_have_text("bad thing")
        expect(inspector).to_contain_text('"summary": "built"')
        expect(inspector).not_to_contain_text("[object Object]")
        expect(inspector).to_contain_text("cleanup was confirmed before this record was stored")
        run["steps"][0].update({"status": "failed", "script_receipt": None})
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='build']").click()
        expect(inspector).to_contain_text("No record was stored, so cleanup and any output are unknown")

    def test_telemetry_says_when_the_executed_model_or_tokens_are_not_fully_recorded(self):
        run = self.graph_run()
        run["steps"][2]["telemetry"].pop("model")
        run["steps"][2]["telemetry"].update({"tokens": {"inputTokens": 5}, "usage_runs": 1})
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='spec']").click()
        inspector = self.page.locator(".step-inspector")
        expect(inspector).to_contain_text("CLI-reported model: unavailable (not recorded)")
        expect(inspector).to_contain_text("Only 1 of 2 runs reported token counts")

    def test_home_active_run_steps_open_the_full_inspector_from_the_keyboard(self):
        run = self.graph_run()
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "running", "updated_at": 1,
                                        "steps": [{"id": 3, "step_key": "spec", "status": "running", "attempt": 2}]}]
        self.open_activity()
        button = self.page.locator("#insp-working button.insp-step[data-step-key='spec']")
        button.focus()
        self.page.keyboard.press("Enter")
        panel = self.page.locator("#insp-working")
        expect(panel.locator(".step-inspector")).to_contain_text("Run r1 · executed definition revision 1")
        expect(panel.locator(".step-inspector")).to_contain_text("Reworks: 1")
        expect(button).to_be_focused()
        self.assertEqual([p for p in self.posts_except_preview() if "stream-ticket" not in p[1]], [])

    def test_parallel_join_is_a_selectable_node_with_its_own_explanation(self):
        run = self.graph_run()
        child = lambda key: {"key": key, "kind": "mission", "agent": "assistant", "title": key, "brief": "b", "done_when": "d", "depends_on": ["build"]}
        run["definition"]["steps"] = [
            {"key": "build", "kind": "script", "command": "cargo", "args": [], "timeout_seconds": 30, "depends_on": []},
            {"key": "fan", "kind": "parallel", "depends_on": ["build", "left", "right"], "steps": [child("left"), child("right")]},
            {"key": "after", "kind": "gate", "prompt": "Go?", "depends_on": ["fan"], "send_back_targets": []}]
        self.open("#/workflow-run/r1")
        expect(self.page.locator("svg.dag g.dag-node")).to_have_count(5)
        join = self.page.locator("g.dag-node[data-step-key='fan']")
        expect(join).to_contain_text("Parallel group")
        join.focus()
        self.page.keyboard.press("Enter")
        expect(join).to_have_attribute("aria-pressed", "true")
        expect(self.page.locator(".step-inspector")).to_contain_text("Completes only when its 2 child steps (left, right)")
        self.assertEqual(self.posts_except_preview(), [])

    def test_inspector_and_arrow_ids_are_unique_when_several_dags_render(self):
        run = self.graph_run()
        self.desk["workflows"] = [{"id": "wf1", "name": "Ship it", "revision": 3, "description": "", "definition": run["definition"]},
                                  {"id": "wf2", "name": "Other", "revision": 1, "description": "", "definition": run["definition"]}]
        self.open("#/workflows")
        for key in ("wf1", "wf2"):
            self.page.locator(f"#workflows-list article[data-workflow-id='{key}'] g.dag-node[data-step-key='spec']").click()
        self.assertEqual(self.page.evaluate(
            "() => { const ids = [...document.querySelectorAll('[id]')].map((e) => e.id); return ids.length - new Set(ids).size; }"), 0)

    def test_editor_adds_a_script_and_blocks_malformed_or_duplicate_routes_without_losing_the_draft(self):
        gates = [{"key": k, "kind": "gate", "prompt": "ok", "depends_on": [], "send_back_targets": []} for k in ("next", "a", "b")]
        wf = {"id": "wf1", "name": "Ship it", "revision": 3, "description": "", "definition": {"steps": gates}}
        self.desk["workflows"] = [wf]
        self.api_get["/api/workflows/wf1"] = (200, {"workflow": wf, "runs": []})
        self.open("#/workflows")
        self.page.get_by_role("button", name="Edit").first.click()
        dialog = self.page.locator("#workflow-editor")
        dialog.get_by_role("button", name="Add script").click()
        script = dialog.locator("fieldset[data-step-kind='script']")
        targets = script.get_by_role("group", name="Steps to run")
        script.get_by_label("Command").fill("cargo")
        script.get_by_role("button", name="Add route").click()
        script.get_by_label("Route label").nth(0).fill("\u2003 ")
        targets.nth(0).get_by_label("next", exact=True).check()
        dialog.get_by_role("button", name="Save workflow").click()
        expect(dialog.locator("[role=alert]")).to_contain_text("needs a label")
        script.get_by_label("Route label").nth(0).fill("ok")
        script.get_by_role("button", name="Add route").click()
        script.get_by_label("Route label").nth(1).fill("ok")
        targets.nth(1).get_by_label("b", exact=True).check()
        dialog.get_by_role("button", name="Save workflow").click()
        expect(dialog.locator("[role=alert]")).to_contain_text('Route label "ok" appears more than once')
        self.assertNotIn("/api/workflows/wf1", self.bodies)
        expect(script.get_by_label("Command")).to_have_value("cargo")
        script.get_by_role("button", name="Remove route").nth(1).click()
        targets.nth(0).get_by_label("next", exact=True).uncheck()
        targets.nth(0).get_by_label("a", exact=True).check()
        dialog.get_by_role("button", name="Save workflow").click()
        expect(self.page.locator("#toasts")).to_contain_text("Workflow saved")
        saved = self.bodies["/api/workflows/wf1"]["definition"]["steps"][-1]
        self.assertEqual((saved["kind"], saved["command"], saved["routes"]), ("script", "cargo", {"ok": ["a"]}))

    def test_receipt_wording_for_cleanup_in_progress_and_error_only_receipts(self):
        run = self.graph_run()
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='build']").click()
        inspector = self.page.locator(".step-inspector")
        expect(inspector).not_to_contain_text("script has stopped")
        expect(inspector).to_contain_text("not confirmed")
        run["steps"][0].update({"status": "failed", "script_receipt": {"error": "wait failed: boom"}})
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='build']").click()
        expect(inspector).to_contain_text("wait failed: boom")
        expect(inspector).not_to_contain_text("cleanup was confirmed")

    def open_mission(self, code):
        self.page.keyboard.press("Control+k")
        self.page.locator("#palette-input").fill(code)
        self.page.keyboard.press("Enter")
        dialog = self.page.locator("#dlg-task")
        expect(dialog).to_contain_text(code)
        return dialog

    def test_mission_dialog_shows_the_exact_current_attempt_deliverables_with_preview(self):
        self.desk["tasks"].append({"id": 23, "code": "T-23", "title": "Bound", "status": "done", "result": "Done", "workspace": "C:\\w",
                                   "workflow_step_run_id": 41, "route": "small"})
        self.desk["workflow_runs"] = [{"id": "r1", "run_number": 23, "workflow_id": "wf1", "status": "done", "workspace": "C:\\w", "steps": [
            {"id": 41, "step_key": "plan", "kind": "mission", "attempt": 2, "status": "done", "task_id": 23,
             "refs": [{"kind": "file", "label": "doc", "value": "out/plan.md"}, {"kind": "file", "label": "bare", "value": "out/bare.md"},
                      {"kind": "url", "label": "u", "value": "https://example.test/p"}],
             "ref_preview": {"index": 0, **self.local_proof(b"<b>plan</b>")}}]}]
        self.watch_local_reads()
        self.open()
        panel = self.open_mission("T-23")
        section = panel.locator(".task-sec", has_text="Deliverables")
        expect(panel.get_by_role("link", name="Open workflow run")).to_have_attribute("href", "#/workflow-run/r1")
        tech = panel.locator("details[data-technical]")
        expect(tech.get_by_text("Run r1 · step plan · step ID 41 · attempt 2", exact=True)).not_to_be_visible()
        tech.locator("summary").click()
        expect(tech.get_by_text("Run r1 · step plan · step ID 41 · attempt 2", exact=True)).to_be_visible()
        expect(tech.get_by_text("Route: small", exact=True)).to_be_visible()
        expect(section).to_contain_text("bare · out/bare.md")
        expect(section.get_by_role("button", name="Choose a local file to preview")).to_have_count(1)
        self.assertEqual(len(self.choosers), 0)
        self.choose_local(section.get_by_role("button", name="Choose a local file to preview"), "plan.md", b"<b>plan</b>")
        expect(section.locator(".ref-preview pre")).to_have_text("<b>plan</b>")
        self.desk["workflow_runs"][0]["steps"][0]["ref_preview"] = self.local_proof(b"<b>next</b>")
        expect(section.locator(".ref-preview")).to_have_count(0, timeout=8000)
        self.assertEqual([r for r in self.requests if "/refs/" in r[1]], [])

    def test_mission_dialog_offers_no_preview_for_a_superseded_attempt(self):
        self.desk["tasks"].append({"id": 23, "code": "T-23", "title": "Bound", "status": "done", "result": "Done", "workspace": "C:\\w",
                                   "workflow_step_run_id": 41})
        step = lambda sid, attempt, task: {"id": sid, "step_key": "plan", "kind": "mission", "attempt": attempt, "status": "done",
                                            "task_id": task, "refs": [{"kind": "file", "label": "doc", "value": "out/plan.md"}],
                                            "ref_preview": {"index": 0, **self.local_proof(b"old")}}
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "running", "workspace": "C:\\w",
                                       "steps": [step(41, 1, 23), step(42, 2, 25)]}]
        self.open()
        section = self.open_mission("T-23").locator(".task-sec", has_text="Deliverables")
        expect(section).to_contain_text("doc · out/plan.md")
        expect(section.get_by_role("button", name="Choose a local file to preview")).to_have_count(0)

    def test_mission_dialog_keeps_long_and_many_refs_whole_inert_and_inside_the_dialog(self):
        long_value = "https://example.test/<i>" + "v" * 3000 + "/END-OF-VALUE"
        refs = [{"kind": "url" if i == 49 else "commit", "label": f"ref-{i}", "value": long_value if i == 49 else f"sha-{i}"}
                for i in range(50)]
        self.desk["tasks"].append({"id": 24, "code": "T-24", "title": "Plain", "status": "done", "result": "Done", "workspace": "C:\\w",
                                   "route": "full", "refs": refs})
        self.open()
        dialog = self.open_mission("T-24")
        section = dialog.locator(".task-sec", has_text="Deliverables")
        self.assertEqual(section.locator("li").count(), 50)
        expect(section).to_contain_text(long_value)
        self.assertEqual(section.locator("i, a, script, img").count(), 0)
        for size in ({"width": 1440, "height": 900}, {"width": 390, "height": 844}):
            with self.subTest(width=size["width"]):
                self.page.set_viewport_size(size)
                self.page.wait_for_timeout(100)
                fit = dialog.evaluate("""(d) => {
                    const box = d.getBoundingClientRect();
                    const wide = [...d.querySelectorAll('.step-refs, .step-refs li, .step-refs .mono')]
                        .filter((e) => e.getBoundingClientRect().right > box.right + 1 || e.scrollWidth > e.clientWidth + 1).length;
                    return { wide, inner: d.scrollWidth - d.clientWidth, page: document.documentElement.scrollWidth - innerWidth,
                             left: box.left, right: box.right, view: innerWidth };
                }""")
                self.assertEqual((fit["wide"], fit["page"]), (0, 0), fit)
                self.assertLessEqual(fit["inner"], 0, fit)
                self.assertTrue(fit["left"] >= 0 and fit["right"] <= fit["view"], fit)

    def test_mission_dialog_lists_refs_of_a_mission_outside_any_workflow_as_inert_text(self):
        self.desk["tasks"].append({"id": 24, "code": "T-24", "title": "Plain", "status": "done", "result": "Done", "workspace": "C:\\w",
                                   "route": "full", "refs": [{"kind": "file", "label": "doc", "value": "<b>out.md</b>"}]})
        self.open()
        dialog = self.open_mission("T-24")
        section = dialog.locator(".task-sec", has_text="Deliverables")
        expect(dialog.locator("details[data-technical]").get_by_text("Route: full")).not_to_be_visible()
        expect(section).to_contain_text("doc · <b>out.md</b>")
        self.assertEqual(section.locator("b").count(), 0)
        expect(section.get_by_role("button", name="Choose a local file to preview")).to_have_count(0)

    def test_home_run_details_drop_stale_data_and_offer_a_retry(self):
        run = self.graph_run()
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "running", "updated_at": 1,
                                        "steps": [{"id": 3, "step_key": "spec", "status": "running", "attempt": 2}]}]
        good = self.api_get["/api/workflow-runs/r1"]
        self.api_get["/api/workflow-runs/r1"] = (503, {"error": {"code": "DOWN", "message": "offline"}})
        self.open_activity()
        self.page.locator("#insp-working button.insp-step[data-step-key='spec']").click()
        panel = self.page.locator("#insp-working")
        expect(panel).to_contain_text("Step details unavailable: offline")
        expect(panel.locator(".step-inspector")).to_have_count(0)
        self.api_get["/api/workflow-runs/r1"] = good
        panel.get_by_role("button", name="Try again").click()
        expect(panel.locator(".step-inspector")).to_contain_text("Reworks: 1")

    def test_home_active_step_telemetry_refreshes_while_the_row_is_unchanged(self):
        run = self.graph_run()
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "running", "updated_at": 1,
                                        "steps": [{"id": 3, "step_key": "spec", "status": "running", "attempt": 2}]}]
        run["steps"][2]["status"] = "running"
        self.open_activity()
        self.page.locator("#insp-working button.insp-step[data-step-key='spec']").click()
        panel = self.page.locator("#insp-working")
        expect(panel.locator(".step-inspector")).to_contain_text("Tool calls recorded: 3")
        run["steps"][2]["telemetry"]["tool_calls_recorded"] = 7
        expect(panel.locator(".step-inspector")).to_contain_text("Tool calls recorded: 7", timeout=8000)

    def test_home_never_fetches_run_details_for_a_hidden_panel_or_another_project(self):
        self.graph_run()
        self.desk["sessions"].append({"id": "working", "state": "running", "workspace": "C:\\w"})
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "running", "updated_at": 1, "workspace": "C:\\w",
                                        "steps": [{"id": 3, "step_key": "spec", "status": "running", "attempt": 2}]}]
        count = lambda: self.page.evaluate("performance.getEntriesByName(location.origin + '/api/workflow-runs/r1').length")
        self.open()
        expect(self.page.locator("#inspector-body")).to_be_hidden()
        self.assertEqual(count(), 0)
        self.page.locator("#inspector-toggle").click()
        self.page.locator("#insp-working button.insp-step[data-step-key='spec']").click()
        expect(self.page.locator("#insp-working .step-inspector")).to_be_visible()
        self.page.locator("#inspector-toggle").click()
        before = count()
        self.page.wait_for_timeout(4500)
        self.assertEqual(count(), before, "a hidden panel must not poll")
        self.page.locator("#inspector-toggle").click()
        expect(self.page.locator("#insp-working .step-inspector")).to_be_visible()
        self.desk["workspaces"].append({"id": 2, "name": "Other", "path": "C:\\other"})
        self.page.locator("#project-filter").select_option("C:\\other")
        self.page.wait_for_timeout(500)
        before = count()
        self.page.wait_for_timeout(4500)
        self.assertEqual(count(), before, "a run outside the active project must not poll")
        expect(self.page.locator("#insp-working .step-inspector")).to_have_count(0)
        expect(self.page.locator("#insp-working")).to_contain_text("Nothing is running")

    def test_home_polls_only_the_last_run_selected_across_dags(self):
        run = self.graph_run()
        other = {**copy.deepcopy(run), "id": "r2"}
        self.api_get["/api/workflow-runs/r2"] = (200, {"run": other})
        self.desk["workflow_runs"] = [run, other]
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='spec']").click()
        self.page.evaluate("location.hash = '#/workflow-run/r2'")
        expect(self.page.locator("#workflow-run-detail h1")).to_contain_text("Run 1")
        self.page.locator("g.dag-node[data-step-key='build']").click()
        self.page.evaluate("location.hash = '#/'")
        self.page.locator("#inspector-toggle").click()
        panel = self.page.locator("#insp-working")
        expect(panel.locator(".step-inspector").last).to_contain_text("Run r2")
        expect(panel.locator("button[aria-pressed=true]")).to_have_count(1)
        before = self.gets.count("/api/workflow-runs/r1")
        selected_before = self.gets.count("/api/workflow-runs/r2")
        self.page.wait_for_timeout(4500)
        self.assertEqual(before, self.gets.count("/api/workflow-runs/r1"))
        self.assertGreater(self.gets.count("/api/workflow-runs/r2"), selected_before)
        expect(panel.locator(".step-inspector")).to_have_count(1)

    def test_late_home_detail_does_not_survive_leaving_and_returning(self):
        run = self.graph_run()
        self.desk["workflow_runs"] = [run]
        held = []
        self.page.route("**/api/workflow-runs/r1", lambda route: held.append(route), times=1)
        self.open_activity()
        panel = self.page.locator("#insp-working")
        with self.page.expect_request("**/api/workflow-runs/r1"):
            panel.locator("button[data-step-key=spec]").click()
        expect(panel).to_contain_text("Loading step details")
        self.page.evaluate("location.hash = '#/inbox'")
        expect(self.page.locator("#inspector")).to_be_hidden()
        stale = copy.deepcopy(run)
        stale["steps"][2]["telemetry"]["tool_calls_recorded"] = 99
        with self.page.expect_request_finished(lambda req: req.url.endswith("/api/workflow-runs/r1")):
            held.pop().fulfill(json={"run": stale})
        expect(panel.locator(".step-inspector")).to_have_count(0)
        self.page.evaluate("location.hash = '#/'")
        expect(panel.locator(".step-inspector")).to_contain_text("Tool calls recorded: 3")

    def test_home_settled_step_does_not_refetch_its_run_on_every_poll(self):
        self.graph_run()
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "running", "updated_at": 1,
                                        "steps": [{"id": 3, "step_key": "spec", "status": "done", "attempt": 2}]}]
        self.open_activity()
        self.page.locator("#insp-working button.insp-step[data-step-key='spec']").click()
        expect(self.page.locator("#insp-working .step-inspector")).to_be_visible()
        before = self.page.evaluate("performance.getEntriesByName(location.origin + '/api/workflow-runs/r1').length")
        self.page.wait_for_timeout(4500)
        after = self.page.evaluate("performance.getEntriesByName(location.origin + '/api/workflow-runs/r1').length")
        self.assertEqual(before, after)

    def test_editor_round_trips_route_labels_that_are_object_property_names(self):
        gates = [{"key": f"t{i}", "kind": "gate", "prompt": "ok", "depends_on": [], "send_back_targets": []} for i in range(8)]
        wf = {"id": "wf1", "name": "Ship it", "revision": 3, "description": "", "definition": {"steps": gates}}
        self.desk["workflows"] = [wf]
        self.api_get["/api/workflows/wf1"] = (200, {"workflow": wf, "runs": []})
        self.open("#/workflows")
        self.page.get_by_role("button", name="Edit").first.click()
        dialog = self.page.locator("#workflow-editor")
        dialog.get_by_role("button", name="Add script").click()
        script = dialog.locator("fieldset[data-step-kind='script']")
        script.get_by_label("Command").fill("cargo")
        labels = ["__proto__", "constructor", "toString", "a: b", " pad ", "x,y", "tab\u00e9", "\ufeff"]
        for i, label in enumerate(labels):
            script.get_by_role("button", name="Add route").click()
            script.get_by_label("Route label").nth(i).fill(label)
            script.get_by_role("group", name="Steps to run").nth(i).get_by_label(f"t{i}", exact=True).check()
        dialog.get_by_role("button", name="Save workflow").click()
        expect(self.page.locator("#toasts")).to_contain_text("Workflow saved")
        saved = self.bodies["/api/workflows/wf1"]["definition"]["steps"][-1]
        self.assertEqual(saved["routes"], {label: [f"t{i}"] for i, label in enumerate(labels)})
        wf["definition"] = {"steps": [saved]}
        self.api_get["/api/workflows/wf1"] = (200, {"workflow": wf, "runs": []})
        self.page.get_by_role("button", name="Edit").first.click()
        again = self.page.locator("#workflow-editor fieldset[data-step-kind='script']")
        values = [again.get_by_label("Route label").nth(i).input_value() for i in range(len(labels))]
        self.assertEqual(values, labels)

    def test_home_shows_only_the_latest_attempt_of_each_step(self):
        self.graph_run()
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "running", "updated_at": 1, "steps": [
            {"id": 2, "step_key": "spec", "status": "done", "attempt": 1},
            {"id": 3, "step_key": "spec", "status": "running", "attempt": 2}]}]
        self.open_activity()
        buttons = self.page.locator("#insp-working button.insp-step")
        expect(buttons).to_have_count(1)
        expect(buttons.first).to_contain_text("attempt 2")

    def test_lost_start_response_retries_the_original_request_even_after_the_form_is_edited(self):
        self.desk["workflows"][0]["definition"] = {"steps": [{"key": "g", "kind": "gate", "prompt": "ok", "depends_on": []}]}
        self.api_errors["/api/workflows/wf1/runs"] = (503, "UNAVAILABLE", "down")
        self.open("#/workflows")
        self.page.get_by_role("button", name="Start run").click()
        dialog = self.page.locator("#workflow-start")
        dialog.get_by_label("Workspace").fill("C:\\w")
        dialog.get_by_label("Inputs (JSON object)").fill('{"topic":"first"}')
        dialog.get_by_role("button", name="Start").click()
        expect(self.page.locator("#toasts")).to_contain_text("down")
        first = dict(self.bodies["/api/workflows/wf1/runs"])
        dialog.get_by_label("Inputs (JSON object)").fill('{"topic":"changed"}')
        expect(dialog.get_by_label("Inputs (JSON object)")).to_be_editable()
        dialog.get_by_role("button", name="Start").click()
        self.assertEqual(self.bodies["/api/workflows/wf1/runs"], first)
        self.assertEqual(first["inputs"], {"topic": "first"})

    def test_confirmed_script_retry_displays_and_sends_only_its_original_operation(self):
        wf = self.desk["workflows"][0]
        args = ["", "two\nlines", "\u2603"]
        wf["definition"]["steps"] = [{"key": "verify", "kind": "script", "command": r"C:\fixture\verify.exe", "args": args}]
        path = "/api/workflows/wf1/runs"
        self.api_errors[path] = (503, "UNAVAILABLE", "No receipt")
        self.open("#/workflows")
        start = self.page.get_by_role("button", name="Start run")
        start.click()
        dialog = self.page.locator("#workflow-start")
        dialog.get_by_label("Workspace").fill(r"C:\fixture")
        dialog.get_by_label("Inputs").fill('{"scope":"fixture"}')
        approve = dialog.get_by_role("button", name="Approve scripts and start")
        approve.click()
        expect(dialog.get_by_label("Workspace")).not_to_be_editable()
        original = self.bodies[path]
        self.assertEqual(original["script_trust"], {"workspace": r"C:\fixture", "revision": 1, "definition": wf["definition"]})
        dialog.get_by_role("button", name="Close").click()
        wf.update({"revision": 2, "definition": {"steps": []}})
        self.page.evaluate("async () => (await import('/ui/modules/core.js')).poll()")
        start.click()
        expect(dialog).to_contain_text("Revision 1")
        self.assertEqual(json.loads(dialog.locator("pre").inner_text()), original["script_trust"]["definition"]["steps"])
        expect(dialog.get_by_label("Inputs")).not_to_be_editable()
        with self.page.expect_request("**/api/workflows/wf1/runs"):
            approve.click()
        self.assertEqual(self.bodies[path], original)


class ProjectConversationTests(WorkbenchHarness):
    """Exercise project-scoped UI requests; the native session API is stubbed, not an inference run."""
    def setUp(self):
        super().setUp()
        self.one, self.two = "/tmp/one/shared", "/tmp/two/shared"
        self.desk["workspaces"] = [{"id": i, "name": "shared", "path": path}
                                   for i, path in enumerate((self.one, self.two), 1)]
        for project in self.desk["workspaces"]:
            self.api_get[f"/api/projects/{project['id']}"] = (200, {
                "project": project, "missions": [], "channel": [], "messages": [], "memory": []})
        self.desk["agents"] += [{"id": "one", "name": "Engineer", "tool": "agency", "model": "original-model"},
                                 {"id": "two", "name": "Writer", "tool": "copilot", "model": "other-model"}]
        self.desk["settings"]["default_agent"] = "one"
        self.rows = [
            {"id": f"native-{i}", "name": f"Chat {i}", "state": "idle",
             "project_id": i, "project": path, "workspace": path,
             "agent_id": "one", "agent_name": "Engineer", "tool": "agency", "model": "original-model"}
            for i, path in enumerate((self.one, self.two), 1)]
        self.desk["sessions"] += self.rows
        self.history_requests = []
        self.history_held = []
        self.hold_one = False
        self.page.route("**/api/conversations**", self.serve_history)

    def serve_history(self, route):
        from urllib.parse import parse_qs
        path = parse_qs(urlsplit(route.request.url).query)["workspace"][0]
        self.history_requests.append(path)
        rows = [r for r in self.rows if r["project"] == path]
        payload = {"conversations": rows, "next": None}
        if self.hold_one and path == self.one:
            self.history_held.append((route, payload))
        else:
            route.fulfill(json=payload)

    def history(self):
        return self.page.locator("#project-conversation-directory")

    def test_existing_native_session_keeps_project_and_runtime_after_reload(self):
        self.open("#/projects/1")
        self.page.get_by_role("tab", name="Conversations", exact=True).click()
        expect(self.history()).to_contain_text("Chat 1")
        expect(self.history()).not_to_contain_text("Chat 2")
        expect(self.page).to_have_url("https://krino.test/#/projects/1/conversations")
        self.assertEqual(self.history_requests, [self.one])
        self.history().get_by_role("link", name="Chat 1 · Idle").click()
        self.assertEqual([p for p in self.posts if not p[1].endswith("/stream-ticket")], [], "Opening a chat must not dispatch work")
        self.desk["settings"].update(default_agent="two", default_tool="copilot", default_model="other-model")
        self.page.evaluate("localStorage.setItem('krino.project', JSON.stringify('/tmp/two/shared'))")
        self.page.reload()
        self.page.locator("#sv-pill").click()
        expect(self.page.locator("#sv-pill-pop")).to_contain_text("original-model")
        self.page.keyboard.press("Escape")
        expect(self.page.locator("#sv-head")).to_contain_text("Engineer")
        chip = self.page.locator("#sv-head a[href='#/projects/1/conversations']")
        expect(chip).to_have_attribute("title", self.one)
        self.page.locator("#sv-head").get_by_role("button", name="Resume", exact=True).click()
        expect(self.page).to_have_url("https://krino.test/#/session/native-1")
        self.assertEqual([p for p in self.posts if not p[1].endswith("/stream-ticket")], [("POST", "/api/sessions/native-1/resume")])
        self.assertEqual(self.bodies["/api/sessions/native-1/resume"], {})
        chip.click()
        expect(self.history()).to_contain_text("Chat 1")
        expect(self.history()).not_to_contain_text("Chat 2")

    def test_new_chat_and_drafts_are_scoped_to_exact_project_and_create_no_mission(self):
        self.open("#/projects/1/conversations")
        expect(self.history()).to_contain_text("Chat 1")
        self.page.locator("#btn-new").click()
        self.page.locator("#nw-brief").fill("Separate reviewed mission draft")
        self.page.locator("#nw-review").check()
        self.page.locator("#nw-reviewer").select_option("two")
        self.page.locator("#dlg-new [data-close]").first.click()
        self.page.locator("#project-conversation-add").click()
        expect(self.page.locator("#dlg-new")).to_be_visible()
        expect(self.page.locator("#new-title")).to_have_text("New conversation")
        expect(self.page.locator("#nw-brief")).to_have_value("")
        expect(self.page.locator("#nw-review")).not_to_be_checked()
        expect(self.page.locator("#nw-review-row")).not_to_be_visible()
        expect(self.page.locator("#nw-ws")).to_have_value(self.one)
        expect(self.page.locator("#nw-start")).not_to_be_visible()
        expect(self.page.locator("#nw-board")).not_to_be_visible()
        self.page.locator("#nw-brief").fill("First private draft")
        self.page.locator("#nw-agent").select_option("two")
        self.page.locator("#dlg-new [data-close]").first.click()
        self.page.evaluate("location.hash = '#/projects/2/conversations'")
        expect(self.history()).to_contain_text("Chat 2")
        expect(self.history()).not_to_contain_text("Chat 1")
        self.page.locator("#project-conversation-add").click()
        expect(self.page.locator("#nw-ws")).to_have_value(self.two)
        expect(self.page.locator("#nw-brief")).to_have_value("")
        expect(self.page.locator("#nw-agent")).to_have_value("one")
        self.page.locator("#nw-brief").fill("Second private draft")
        self.page.locator("#dlg-new [data-close]").first.click()
        self.page.evaluate("location.hash = '#/projects/1/conversations'")
        expect(self.history()).to_contain_text("Chat 1")
        self.page.reload()
        expect(self.history()).to_contain_text("Chat 1")
        self.page.locator("#project-conversation-add").click()
        expect(self.page.locator("#nw-brief")).to_have_value("First private draft")
        expect(self.page.locator("#nw-agent")).to_have_value("two")
        fresh = {"id": "fresh-1", "name": "Fresh conversation", "state": "idle",
                 "project_id": 1, "project": self.one, "workspace": self.one,
                 "agent_id": "two", "agent_name": "Writer", "tool": "copilot", "model": "other-model"}
        self.api_post["/api/sessions"] = {"session": fresh}
        self.desk["sessions"].append(fresh)
        self.rows.insert(0, fresh)
        # Keyboard submission is a chat as well, never a mission.
        self.page.locator("#nw-brief").press("Control+Enter")
        expect(self.page).to_have_url("https://krino.test/#/session/fresh-1")
        self.assertEqual([p for p in self.posts if not p[1].endswith("/stream-ticket")], [("POST", "/api/sessions")])
        self.assertEqual(self.bodies["/api/sessions"],
                         {"prompt": "First private draft", "workspace": self.one, "agent": "two"})
        self.page.locator("#sv-head a[href='#/projects/1/conversations']").click()
        expect(self.history()).to_contain_text("Fresh conversation")
        self.page.locator("#btn-new").click()
        expect(self.page.locator("#nw-brief")).to_have_value("Separate reviewed mission draft")
        expect(self.page.locator("#nw-review")).to_be_checked()
        expect(self.page.locator("#nw-reviewer")).to_have_value("two")
        self.page.locator("#dlg-new [data-close]").first.click()
        self.page.evaluate("location.hash = '#/projects/2/conversations'")
        expect(self.history()).to_contain_text("Chat 2")
        self.page.locator("#project-conversation-add").click()
        expect(self.page.locator("#nw-brief")).to_have_value("Second private draft")

    def test_late_history_from_same_named_project_is_ignored(self):
        self.hold_one = True
        self.open("#/projects/1/conversations")
        self.page.wait_for_function("document.querySelector('#ppanel-conversations').hidden === false")
        for _ in range(30):
            if self.history_held:
                break
            self.page.wait_for_timeout(50)
        self.assertEqual(len(self.history_held), 1)
        self.page.evaluate("location.hash = '#/projects/2/conversations'")
        expect(self.history()).to_contain_text("Chat 2")
        route, payload = self.history_held.pop()
        route.fulfill(json=payload)
        self.page.wait_for_timeout(100)
        expect(self.history()).not_to_contain_text("Chat 1")
        self.assertEqual(self.posts, [])


class RuntimeMachineTests(WorkbenchHarness):
    """The real Settings editor uses persisted runtime IDs, never machine credentials."""

    def setUp(self):
        super().setUp()
        self.choices = [{"id": "studio", "name": "Studio"}, {"id": "studio-2", "name": "Studio"}]
        self.runtime = {"id": "relay-cli", "name": "Remote worker", "driver": "relay",
                        "config": {"machine_id": "studio", "cli": "opencode", "adapter": "opencode",
                                   "worker_tools": True, "has_secret": False},
                        "status": {}, "models": [], "tiers": {}}
        self.persist(self.runtime)

    def persist(self, runtime):
        self.desk["runtimes"] = [copy.deepcopy(runtime)]
        self.api_get["/api/settings"] = (200, {**self.desk["settings"], "machine_choices": self.choices,
                                             "runtimes": self.desk["runtimes"]})
        self.api_get["/api/runtimes/relay-cli"] = (200, {"runtime": runtime})

    def open_clis(self):
        self.open("#/settings/clis")
        self.card = self.page.locator("#runtimes-list article").filter(has_text="Remote worker")
        expect(self.card).to_be_visible()
        mid = self.desk["runtimes"][0]["config"].get("machine_id")
        if mid in {m["id"] for m in self.choices}:
            expect(self.card).to_contain_text(f"Studio ({mid})")
        elif mid:
            expect(self.card).to_contain_text(f"{mid} (unavailable)")

    def edit(self):
        self.card.get_by_role("button", name="Configure").click()
        return self.page.locator("#dlg-runtime")

    def test_switch_same_named_machine_preserves_exact_id_and_requires_explicit_test(self):
        self.runtime["status"] = {"ok": True, "note": "Relay ready", "checked_at": STAMP}
        self.persist(self.runtime)
        self.open_clis()
        expect(self.card).to_contain_text("Studio (studio)")
        expect(self.card).to_contain_text("Last relay connectivity check passed")
        expect(self.card).to_contain_text("CLI execution not tested")
        dlg = self.edit()
        machine = dlg.get_by_label("Paired machine", exact=True)
        expect(machine).to_have_value("studio")
        expect(machine.locator("option[value='studio-2']")).to_have_text("Studio (studio-2)")
        expect(dlg.locator("#rt-driver")).to_be_disabled()
        expect(dlg.locator("[name=secret]")).to_have_count(0)
        machine.select_option("studio-2")
        updated = {**self.runtime, "config": {**self.runtime["config"], "machine_id": "studio-2"},
                   "status": {}}
        self.api_post["/api/runtimes/relay-cli"] = {"runtime": updated}
        self.persist(updated)
        dlg.get_by_role("button", name="Save", exact=True).click()
        expect(dlg).not_to_be_visible()
        self.assertEqual(self.bodies["/api/runtimes/relay-cli"]["config"], {
            "machine_id": "studio-2", "cli": "opencode", "worker_tools": True, "adapter": "opencode",
            "default_workdir": ""})
        self.assertEqual(self.posts, [("POST", "/api/runtimes/relay-cli")])
        expect(self.card).to_contain_text("Studio (studio-2)")
        expect(self.card).to_contain_text("Not tested")
        expect(self.card).not_to_contain_text("Relay ready")
        self.open_clis()
        expect(self.card).to_contain_text("Studio (studio-2)")
        dlg = self.edit()
        expect(dlg.get_by_label("Paired machine", exact=True)).to_have_value("studio-2")
        dlg.get_by_role("button", name="Cancel").click()

        failed = {**updated, "status": {"ok": False, "error": "Relay unreachable", "checked_at": STAMP}}
        self.api_errors["/api/runtimes/relay-cli/test"] = (400, "RELAY_OFFLINE", "Relay unreachable")
        self.persist(failed)
        self.card.get_by_role("button", name="Test", exact=True).click()
        expect(self.card).to_contain_text("Last relay connectivity check failed")
        expect(self.card).to_contain_text("Relay unreachable")
        self.assertEqual(self.posts[-1], ("POST", "/api/runtimes/relay-cli/test"))

    def test_unavailable_saved_machine_and_manual_target_do_not_switch_driver(self):
        self.runtime["config"]["machine_id"] = "old-worker"
        self.runtime["status"] = {"ok": True, "note": "Previously reachable"}
        self.persist(self.runtime)
        self.open_clis()
        expect(self.card).to_contain_text("old-worker (unavailable)")
        expect(self.card).to_contain_text("Paired machine unavailable")
        expect(self.card).not_to_contain_text("Previously reachable")
        dlg = self.edit()
        machine = dlg.get_by_label("Paired machine", exact=True)
        expect(machine).to_have_value("old-worker")
        self.api_post["/api/runtimes/relay-cli"] = {"runtime": self.runtime}
        dlg.get_by_role("button", name="Save", exact=True).click()
        expect(dlg).not_to_be_visible()
        self.assertEqual(self.bodies["/api/runtimes/relay-cli"]["config"]["machine_id"], "old-worker")
        dlg = self.edit()
        dlg.get_by_label("Paired machine", exact=True).select_option("__manual")
        dlg.get_by_label("Machine ID", exact=True).fill("manual-worker")
        dlg.locator("[name=relay_mode]").select_option("dispatch")
        updated = {**self.runtime, "config": {"machine_id": "manual-worker", "cli": "opencode",
                                             "worker_tools": False}, "status": {}}
        self.api_post["/api/runtimes/relay-cli"] = {"runtime": updated}
        self.persist(updated)
        dlg.get_by_role("button", name="Save", exact=True).click()
        expect(dlg).not_to_be_visible()
        self.assertEqual(self.bodies["/api/runtimes/relay-cli"]["config"]["machine_id"], "manual-worker")
        self.assertIs(self.bodies["/api/runtimes/relay-cli"]["config"]["worker_tools"], False)
        self.assertNotIn("driver", self.bodies["/api/runtimes/relay-cli"])
        expect(self.card).to_contain_text("Dispatch-only")
        self.assertEqual(self.posts, [("POST", "/api/runtimes/relay-cli")] * 2)

    def test_add_registered_machine_without_probe(self):
        self.open_clis()
        self.page.locator("#btn-add-runtime").click()
        dlg = self.page.locator("#dlg-runtime")
        dlg.locator("#rt-driver").select_option("relay")
        dlg.locator("#rt-name").fill("Second CLI")
        dlg.get_by_label("Paired machine", exact=True).select_option("studio-2")
        created = {**self.runtime, "id": "second-cli", "name": "Second CLI",
                   "config": {**self.runtime["config"], "machine_id": "studio-2"}}
        self.api_post["/api/runtimes"] = {"runtime": created}
        dlg.get_by_role("button", name="Add", exact=True).click()
        expect(dlg).not_to_be_visible()
        self.assertEqual(self.bodies["/api/runtimes"]["driver"], "relay")
        self.assertEqual(self.bodies["/api/runtimes"]["config"]["machine_id"], "studio-2")
        self.assertIs(self.bodies["/api/runtimes"]["auto_test"], False)
        self.assertEqual(self.posts, [("POST", "/api/runtimes")])



class OnboardingFirstUseTests(WorkbenchHarness):
    """First-run wording, optional next steps and existing integration hints."""

    def setUp(self):
        super().setUp()
        self.desk["settings"].update(onboarding_state="pending", agent_seeding="unseeded")
        self.desk["agents"][0]["builtin"] = True
        self.scan = {
            "templates": [
                {"driver": "opencode-acp", "label": "OpenCode (local ACP)", "path": None,
                 "version": "1.2.3", "status": "ready", "recommended": True,
                 "auth": {"state": "unknown", "command": "opencode auth login"}, "capabilities": {}},
                {"driver": "copilot", "label": "GitHub Copilot CLI", "path": None,
                 "version": "1.0.0", "status": "ready", "recommended": None,
                 "auth": {"state": "ready", "command": "Sign in with the Copilot CLI (/login)"},
                 "capabilities": {}},
                {"driver": "agency", "label": "Agency", "path": None,
                 "version": None, "status": "missing", "recommended": None,
                 "auth": {"state": "unknown", "command": "Sign in to Agency"}, "capabilities": {}},
            ],
            "recommended_primary": "opencode-acp",
            "onboarding_state": "pending", "agent_seeding": "unseeded",
        }
        self.api_get["/api/onboarding/scan"] = (200, self.scan)
        self.apply_state = None
        self.requests = []
        self.page.on("request", lambda request: self.requests.append(request.url))

    def route(self, route):
        path = unquote(urlsplit(route.request.url).path)
        if route.request.method == "POST" and path == "/api/onboarding/apply" and self.apply_state:
            self.desk["settings"].update(self.apply_state)
        return super().route(route)

    def linux(self):
        self.context.add_init_script("Object.defineProperty(navigator, 'platform', {get: () => 'Linux x86_64'})")

    def choose_opencode(self):
        self.page.locator(".onboarding-row").filter(has_text="OpenCode (local ACP)").locator(
            "input[type=radio]").check()

    def finish_onboarding(self):
        self.open()
        self.choose_opencode()
        self.page.get_by_role("button", name="Continue", exact=True).click()
        self.page.get_by_role("button", name="Continue", exact=True).click()
        self.page.get_by_role("button", name="Finish setup", exact=True).click()
        expect(self.page.locator("#view-onboarding")).to_be_hidden()

    def test_auth_hints_distinguish_unknown_from_configured_and_use_platform_paths(self):
        self.linux()
        self.open()
        opencode = self.page.locator(".onboarding-row").filter(has_text="OpenCode (local ACP)")
        expect(opencode).to_contain_text("Auth not checked — sign in if needed: opencode auth login")
        expect(opencode).not_to_contain_text("Sign in: opencode auth login")
        copilot = self.page.locator(".onboarding-row").filter(has_text="GitHub Copilot CLI")
        expect(copilot).to_contain_text("Auth configured")
        expect(copilot).not_to_contain_text("Sign in with the Copilot CLI")
        expect(self.page.get_by_label("Executable path override (optional)")).to_have_attribute(
            "placeholder", "/usr/local/bin/the-cli")
        self.choose_opencode()
        self.page.get_by_role("button", name="Continue", exact=True).click()
        expect(self.page.locator(".onboarding-row").filter(has_text="OpenCode (local ACP)")).to_contain_text(
            "Auth not checked — sign in if needed: opencode auth login")
        expect(self.page.get_by_label("Executable path", exact=True)).to_have_attribute(
            "placeholder", "/usr/local/bin/opencode")

    def test_windows_onboarding_keeps_windows_path_examples(self):
        self.context.add_init_script("Object.defineProperty(navigator, 'platform', {get: () => 'Win32'})")
        self.open()
        expect(self.page.get_by_label("Executable path override (optional)")).to_have_attribute(
            "placeholder", "C:\\path\\to\\the\\cli.exe")
        self.choose_opencode()
        self.page.get_by_role("button", name="Continue", exact=True).click()
        expect(self.page.get_by_label("Executable path", exact=True)).to_have_attribute(
            "placeholder", "C:\\path\\to\\opencode.exe")

    def test_windows_addon_folder_uses_windows_path_example(self):
        self.context.add_init_script("Object.defineProperty(navigator, 'platform', {get: () => 'Win32'})")
        self.desk["settings"].update(onboarding_state="applied", agent_seeding="starters")
        self.api_get["/api/addons"] = (200, {"addons": [], "available": []})
        self.open("#/addons")
        expect(self.page.locator("#view-addons")).to_be_visible()
        self.page.locator("#btn-add-addon").click()
        expect(self.page.locator("#adp-folder input[name='path']")).to_have_attribute(
            "placeholder", "C:\\src\\my-skills")
        self.page.locator("#dlg-addon [data-close]").click()

    def test_finish_shows_optional_checklist_and_dismissal_persists(self):
        self.linux()
        self.apply_state = {"onboarding_state": "applied", "agent_seeding": "assistant-only"}
        self.finish_onboarding()
        banner = self.page.locator("#setup-banner")
        expect(banner).to_be_visible()
        expect(banner).to_contain_text("Finish setup: add your first agent so missions can run.")
        expect(banner).to_contain_text("Optional next steps")
        expect(banner).to_contain_text("Requires a Linux x86_64 worker with a TLS certificate and secret environment variable.")
        expect(banner.locator("a[href='#/connections']")).to_contain_text("Connect GitHub")
        expect(banner.locator("a[href='#/addons']")).to_contain_text("Add an add-on or MCP server")
        expect(banner.locator("a[href='#/settings/clis']")).to_contain_text("Pair a remote machine")
        expect(banner).to_contain_text("Expire user authorization tokens")
        expect(banner).to_contain_text("interactive OAuth is not supported yet")
        self.assertEqual(self.page.evaluate("localStorage.getItem('krino.firstUse')"), "true")
        self.assertIn(("POST", "/api/onboarding/apply"), self.posts)
        self.assertFalse(any("/api/connections" in url or "/api/addons" in url or "/api/machines" in url
                             for url in self.requests))
        banner.get_by_role("button", name="Dismiss setup reminder").click()
        expect(banner).to_be_hidden()
        self.assertEqual(self.page.evaluate("localStorage.getItem('krino.firstUse')"), "false")
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        expect(self.page.locator("#setup-banner")).to_contain_text(
            "Finish setup: add your first agent so missions can run.")
        expect(self.page.locator("#setup-banner")).not_to_contain_text("Optional next steps")

    def test_checklist_dismissal_persists_without_worker_reminder(self):
        self.linux()
        self.desk["agents"].append({"id": "coder", "name": "Coder", "role": "Coder"})
        self.apply_state = {"onboarding_state": "applied", "agent_seeding": "starters"}
        self.finish_onboarding()
        banner = self.page.locator("#setup-banner")
        expect(banner).to_contain_text("Optional next steps")
        expect(banner).not_to_contain_text("Finish setup: add your first agent")
        banner.get_by_role("button", name="Dismiss setup reminder").click()
        expect(banner).to_be_hidden()
        self.assertEqual(self.page.evaluate("localStorage.getItem('krino.firstUse')"), "false")
        self.page.reload()
        expect(self.page.locator("#setup-banner")).to_be_hidden()

    def test_existing_assistant_only_desk_keeps_worker_reminder_without_checklist(self):
        self.desk["settings"].update(onboarding_state="applied", agent_seeding="assistant-only")
        self.open()
        banner = self.page.locator("#setup-banner")
        expect(banner).to_be_visible()
        expect(banner).to_contain_text("Finish setup: add your first agent so missions can run.")
        expect(banner).not_to_contain_text("Optional next steps")
        self.assertEqual(banner.locator("a[href='#/connections']").count(), 0)
        self.assertIsNone(self.page.evaluate("localStorage.getItem('krino.firstUse')"))

    def test_existing_integration_surfaces_show_prerequisites(self):
        self.linux()
        self.desk["settings"].update(onboarding_state="applied", agent_seeding="starters")
        self.api_get["/api/connections"] = (200, {"connections": []})
        self.api_get["/api/addons"] = (200, {"addons": [], "available": []})
        self.open("#/connections")
        expect(self.page.locator("#setup-banner")).to_be_hidden()
        self.page.get_by_role("button", name="Connect GitHub").click()
        dialog = self.page.locator("#connection-connect")
        dialog.get_by_role("tab", name="OAuth").click()
        expect(dialog).to_contain_text("OAuth connections belong to one project")
        expect(dialog).to_contain_text("Expire user authorization tokens")
        dialog.get_by_role("button", name="Cancel").click()
        self.page.evaluate("location.hash = '#/addons'")
        expect(self.page.locator("#view-addons")).to_be_visible()
        expect(self.page.locator("#view-addons")).to_contain_text(
            "MCP authentication uses static headers or environment variables; interactive OAuth is not supported yet.")
        self.page.locator("#btn-add-addon").click()
        addon = self.page.locator("#dlg-addon")
        expect(addon.locator("#adp-folder input[name='path']")).to_have_attribute("placeholder", "/path/to/my-skills")
        addon.get_by_role("tab", name="MCP server").click()
        expect(addon.locator("#adp-mcp")).to_contain_text(
            "Authentication uses static headers or environment variables; interactive OAuth is not supported yet.")
        addon.locator("[data-close]").click()

    def test_relay_empty_state_has_copyable_pairing_command(self):
        self.linux()
        self.desk["settings"].update(onboarding_state="applied", agent_seeding="starters")
        self.api_get["/api/settings"] = (200, {
            **self.desk["settings"], "machine_choices": [], "runtimes": []})
        self.api_get["/api/health"] = (200, {"ok": True, "service": "krino", "version": "9.8.7"})
        self.api_get["/api/mcp/key"] = (200, {"configured": False, "endpoint": "https://krino.test/mcp", "keys": []})
        self.open("#/settings/clis")
        hint = self.page.locator("#relay-pairing-hint")
        expect(hint).to_be_visible()
        expect(hint).to_contain_text("Linux x86_64")
        command = "krino machine --name worker-a --url https://127.0.0.1:17879 --tls-cert /trusted/worker-a.pem --secret-env KRINO_WORKER_A_KEY"
        expect(hint.locator("#relay-pairing-command")).to_have_text(command)
        self.page.evaluate("""() => Object.defineProperty(navigator, 'clipboard', {
          configurable: true, value: { writeText: async (text) => { window.__copied = text; } }
        })""")
        hint.get_by_role("button", name="Copy command").click()
        expect(hint.locator("#relay-pairing-status")).to_have_text("Command copied.")
        self.assertEqual(self.page.evaluate("window.__copied"), command)
        self.api_get["/api/settings"] = (200, {
            **self.desk["settings"], "machine_choices": [{"id": "worker-a", "name": "Worker A"}], "runtimes": []})
        self.page.reload()
        expect(self.page.locator("#h-runtimes")).to_be_visible()
        expect(self.page.locator("#relay-pairing-hint")).to_be_hidden()


class RoutineDraftTests(WorkbenchHarness):
    """Real browser controls against stubbed routine responses; occurrence arithmetic is covered by #21."""
    def setUp(self):
        super().setUp()
        self.workspace = self.desk["workspaces"][0]["path"]
        self.desk["agents"] += [{"id": "writer", "name": "Writer", "tool": "agency",
                                 "model": "agent-model", "addons": ["engineering"]},
                                {"id": "reviewer", "name": "Reviewer", "tool": "agency"}]
        self.desk["settings"]["default_agent"] = "writer"
        self.api_get["/api/projects/1"] = (200, {"project": self.desk["workspaces"][0],
                                                  "missions": [], "channel": [], "messages": [], "memory": []})
        self.next_run = "2027-01-06T14:15:00Z"

    def route(self, route):
        path = unquote(urlsplit(route.request.url).path)
        if path.startswith("/api/routines") and route.request.method == "POST":
            body = route.request.post_data_json
            self.posts.append(("POST", path))
            self.bodies[path] = body
            if path == "/api/routines":
                routine = {**copy.deepcopy(body), "id": "weekly-1", "workspace_id": 1,
                           "agent_id": body["agent"], "revision": 1,
                           "next_run_at": self.next_run if body["enabled"] else None}
                self.desk["routines"].append(routine)
            else:
                routine = self.desk["routines"][0]
                if path.endswith("/action"):
                    assert body["revision"] == routine["revision"]
                    assert body["action"] in ("pause", "resume")
                    routine["enabled"] = body["action"] == "resume"
                else:
                    assert body["revision"] == routine["revision"]
                    routine.update(copy.deepcopy(body), agent_id=body["agent"])
                routine["revision"] += 1
                routine["next_run_at"] = self.next_run if routine["enabled"] else None
            route.fulfill(json={"routine": routine})
            return
        super().route(route)

    def open_draft(self):
        self.open("#/projects/1")
        expect(self.page.locator("#project-spaces")).to_be_visible()
        self.page.locator("#btn-new").click()
        expect(self.page.locator("#dlg-new")).to_be_visible()
        expect(self.page.locator("#nw-agent")).to_have_value("writer")

    def routine_dialog(self):
        return self.page.locator("#routine-editor")

    def test_save_cancel_edit_pause_resume_preserves_mission_draft(self):
        self.open_draft()
        task_count = len(self.desk["tasks"])
        text = "Review weekly reports\nOnly summarize findings."
        self.page.locator("#nw-brief").fill(text)
        self.page.locator("#nw-more summary").click()
        self.page.locator("#nw-done").fill("Summary with evidence")
        self.page.locator("#nw-priority").select_option("p1")
        picker = self.page.locator("#nw-model-mount")
        picker.get_by_label("Model", exact=True).select_option("__custom")
        picker.get_by_label("Model ID", exact=True).fill("chosen-native-model")
        self.page.locator("#nw-routine").click()
        dialog = self.routine_dialog()
        expect(dialog.get_by_label("Project folder")).to_have_value(self.workspace)
        expect(dialog.get_by_label("Agent", exact=True)).to_have_value("writer")
        expect(dialog.get_by_label("Mission title")).to_have_value("Review weekly reports")
        expect(dialog.get_by_label("Brief", exact=True)).to_have_value(text)
        expect(dialog.get_by_label("Done when")).to_have_value("Summary with evidence")
        expect(dialog.get_by_label("Priority")).to_have_value("p1")
        expect(dialog.get_by_label("Repeat", exact=True)).to_have_value("weekly")
        expect(dialog.get_by_label("Timezone")).to_have_value("UTC")
        expect(dialog.get_by_label("Model ID", exact=True)).to_have_value("chosen-native-model")
        expect(dialog.get_by_label("Enabled", exact=True)).not_to_be_checked()
        dialog.get_by_label("Mission title").fill("Don't keep this routine draft")
        dialog.get_by_role("button", name="Cancel", exact=True).click()
        expect(dialog).not_to_be_visible()
        expect(self.page.locator("#dlg-new")).to_be_visible()
        expect(self.page.locator("#nw-brief")).to_have_value(text)
        self.assertEqual(self.posts, [])
        self.page.locator("#nw-routine").click()
        expect(dialog.get_by_label("Mission title")).to_have_value("Review weekly reports")
        dialog.get_by_label("Mon", exact=True).uncheck()
        dialog.get_by_label("Wed", exact=True).check()
        dialog.get_by_label("Time (24-hour HH:MM)").fill("14:15")
        dialog.get_by_label("Enabled", exact=True).check()
        dialog.get_by_role("button", name="Create routine").click()
        expect(dialog).not_to_be_visible()
        expect(self.page.locator("#dlg-new")).not_to_be_visible()
        self.assertEqual(self.posts, [("POST", "/api/routines")])
        expected = {"name": "Review weekly reports", "workspace": self.workspace, "agent": "writer",
                    "mission": {"title": "Review weekly reports", "brief": text,
                                "done_when": "Summary with evidence", "priority": "p1",
                                "model": "chosen-native-model"},
                    "repeat": {"kind": "weekly", "weekdays": [3], "time": "14:15", "timezone": "UTC"},
                    "conversation": "fresh", "enabled": True, "pause_after_failures": 3}
        self.assertEqual(self.bodies["/api/routines"], expected)
        self.assertEqual(len(self.desk["routines"]), 1)
        self.assertEqual(len(self.desk["tasks"]), task_count)
        card = self.page.locator("#project-routines [data-routine-id='weekly-1']")
        expect(card).to_contain_text("Wed 14:15, UTC")
        expect(card.locator("time")).to_have_attribute("datetime", "2027-01-06T14:15:00.000Z")
        expect(card).to_contain_text("No occurrences yet.")
        card.get_by_role("button", name="Pause", exact=True).click()
        expect(card).to_contain_text("Next: Paused")
        self.assertEqual(self.bodies["/api/routines/weekly-1/action"], {"revision": 1, "action": "pause"})
        card.get_by_role("button", name="Edit", exact=True).click()
        expect(dialog.get_by_label("Model ID", exact=True)).to_have_value("chosen-native-model")
        expect(dialog.get_by_label("Enabled", exact=True)).not_to_be_checked()
        dialog.get_by_label("Name", exact=True).fill("Weekly report summary")
        dialog.get_by_role("button", name="Save routine", exact=True).click()
        expect(card).to_contain_text("Weekly report summary")
        self.assertEqual(self.bodies["/api/routines/weekly-1"]["mission"], expected["mission"])
        card.get_by_role("button", name="Resume", exact=True).click()
        expect(card.locator("time")).to_have_attribute("datetime", "2027-01-06T14:15:00.000Z")
        self.assertEqual(self.bodies["/api/routines/weekly-1/action"], {"revision": 3, "action": "resume"})
        self.assertEqual([p for _, p in self.posts],
                         ["/api/routines", "/api/routines/weekly-1/action",
                          "/api/routines/weekly-1", "/api/routines/weekly-1/action"])
        self.page.locator("#btn-new").click()
        expect(self.page.locator("#nw-brief")).to_have_value(text)
        expect(self.page.locator("#nw-priority")).to_have_value("p1")
        expect(self.page.locator("#nw-done")).to_have_value("Summary with evidence")

    def test_unsupported_options_are_reported_without_altering_draft(self):
        self.open_draft()
        self.page.locator("#nw-brief").fill("Mission with special settings")
        self.page.locator("#nw-review").check()
        self.page.locator("#nw-reviewer").select_option("reviewer")
        if not self.page.locator("#nw-more").evaluate("(d) => d.open"):
            self.page.locator("#nw-more summary").click()
        self.page.locator("#nw-worktree").check()
        self.page.locator("#nw-tool").select_option("agency")
        self.page.locator("#nw-perm").select_option("read-only")
        self.page.locator("#nw-worker-tools").check()
        self.page.locator("#nw-add-criterion").click()
        self.page.locator("#nw-criteria textarea").fill("Require two proofs")
        self.page.locator("#nw-routine").click()
        error = self.page.locator("#dlg-new .composer-error").filter(has_text="Routines cannot preserve")
        for label in ("independent review", "workspace isolation", "CLI override", "permissions override",
                      "required Krino tools", "acceptance criteria"):
            expect(error).to_contain_text(label)
        expect(self.routine_dialog()).not_to_be_visible()
        expect(self.page.locator("#nw-review")).to_be_checked()
        expect(self.page.locator("#nw-reviewer")).to_have_value("reviewer")
        expect(self.page.locator("#nw-worktree")).to_be_checked()
        expect(self.page.locator("#nw-perm")).to_have_value("read-only")
        expect(self.page.locator("#nw-criteria textarea")).to_have_value("Require two proofs")
        expect(self.page.locator("#nw-brief")).to_have_value("Mission with special settings")
        self.assertEqual(self.posts, [])
        self.assertEqual(self.desk["routines"], [])

    def test_missing_required_values_can_be_filled_and_saved_paused(self):
        self.open_draft()
        self.page.locator("#nw-routine").click()
        dialog = self.routine_dialog()
        dialog.get_by_role("button", name="Create routine").click()
        self.assertEqual(self.posts, [])
        expect(dialog).to_be_visible()
        dialog.get_by_label("Name", exact=True).fill("Weekly check")
        dialog.get_by_label("Mission title").fill("Weekly check")
        dialog.get_by_label("Brief", exact=True).fill("Check the project")
        dialog.get_by_label("Done when").fill("A report is written")
        dialog.get_by_role("button", name="Create routine").click()
        card = self.page.locator("#project-routines [data-routine-id='weekly-1']")
        expect(card).to_contain_text("Next: Paused")
        self.assertEqual(self.posts, [("POST", "/api/routines")])
        self.assertFalse(self.bodies["/api/routines"]["enabled"])
        self.assertEqual(self.bodies["/api/routines"]["mission"]["brief"], "Check the project")
        self.page.locator("#btn-new").click()
        expect(self.page.locator("#nw-brief")).to_have_value("")

    def test_routine_link_follows_distinct_server_occurrences_without_dispatching(self):
        routine = {"id": "weekly-link", "name": "Weekly check", "workspace": self.workspace,
                   "workspace_id": 1, "agent_id": "writer", "revision": 1,
                   "repeat": {"kind": "weekly", "weekdays": [3], "time": "14:15", "timezone": "UTC"},
                   "enabled": True, "next_run_at": self.next_run, "last_run": {"task_id": 71, "status": "succeeded"}}
        self.desk["routines"] = [routine]
        for i in (71, 72):
            task = {"id": i, "code": f"T-{i}", "title": f"Occurrence {i}", "status": "done", "workspace": self.workspace}
            self.desk["tasks"].append(task)
            self.api_get[f"/api/tasks/{i}"] = (200, {"task": task, "subtasks": [], "artifacts": []})
        self.open("#/projects/1")
        self.open_project_tab("Routines")
        card = self.page.locator("#project-routines [data-routine-id='weekly-link']")
        with self.page.expect_request("**/api/tasks/71"):
            card.get_by_role("button", name="T-71", exact=True).click()
        self.page.locator("#dlg-task").get_by_role("button", name="Close", exact=True).click()
        routine.update(last_run={"task_id": 72, "status": "succeeded"})
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        expect(card.get_by_role("button", name="T-71", exact=True)).to_have_count(0)
        with self.page.expect_request("**/api/tasks/72"):
            card.get_by_role("button", name="T-72", exact=True).click()
        self.assertEqual(self.posts, [])
class ProjectWorkflowTests(WorkbenchHarness):
    """Project entry reuses the actual workflow UI and idempotent API request shape."""

    def setUp(self):
        super().setUp()
        self.one, self.two = "/tmp/alpha", "/tmp/beta"
        projects = [{"id": 1, "name": "Alpha", "path": self.one},
                    {"id": 2, "name": "Beta", "path": self.two}]
        tasks = [{"id": 21, "code": "T-21", "title": "Alpha mission", "status": "open", "workspace": self.one},
                 {"id": 22, "code": "T-22", "title": "Generated step", "status": "active",
                  "workspace": self.one, "workflow_step_run_id": 4},
                 {"id": 23, "code": "T-23", "title": "Cancelled", "status": "cancelled", "workspace": self.one},
                 {"id": 24, "code": "T-24", "title": "Beta mission", "status": "open", "workspace": self.two}]
        self.desk["workspaces"] = projects
        self.desk["tasks"] = tasks
        for project in projects:
            self.api_get[f"/api/projects/{project['id']}"] = (200, {
                "project": project, "missions": [t for t in tasks if t["workspace"] == project["path"]],
                "channel": [], "messages": [], "memory": []})
        self.wf = {"id": "wf1", "name": "Issue review", "revision": 1, "description": "Original definition",
                   "definition": {"version": 2, "input_schema": {"type": "object", "required": ["topic"],
                                  "properties": {"topic": {"type": "string"}}}, "steps": [
                       {"key": "prepare", "kind": "task", "role": "Engineer", "title": "Prepare",
                        "brief": "Check {{inputs.topic}}", "done_when": "Ready", "depends_on": []},
                       {"key": "review", "kind": "gate", "prompt": "Ready to accept?",
                        "depends_on": ["prepare"], "send_back_targets": ["prepare"],
                        "gate_policy": {"evaluator": "operator", "route_back_to": ["prepare"]}}]}}
        self.desk["workflows"] = [self.wf, {"id": "old", "name": "Archived workflow", "revision": 3,
                                          "archived": True, "definition": {"steps": []}}]
        self.api_get["/api/workflows/wf1"] = (200, {"workflow": self.wf})
        self.requests = []
        self.saved_runs = {}
        self.history_scopes = []
        self.page.route("**/api/workflow-runs?*", self.run_history)
        self.page.route("**/api/workflows/wf1/runs", self.start_fixture)

    def run_history(self, route):
        from urllib.parse import parse_qs
        scope = int(parse_qs(urlsplit(route.request.url).query)["project_id"][0])
        self.history_scopes.append(scope)
        # Deliberately not present in the globally bounded /api/desk.
        route.fulfill(json={"workflow_runs": [r for r in self.saved_runs.values() if r["workspace_id"] == scope]})

    def start_fixture(self, route):
        body = route.request.post_data_json
        self.requests.append(copy.deepcopy(body))
        run = self.saved_runs.get(body["request_id"])
        if run is None:
            scope = 1 if body["workspace"] == self.one else 2
            run = {"id": f"run-{len(self.saved_runs) + 1}", "workflow_id": "wf1", "run_number": len(self.saved_runs) + 1,
                   "definition_revision": self.wf["revision"], "definition": copy.deepcopy(self.wf["definition"]),
                   "status": "pending", "workspace_id": scope, "workspace": body["workspace"],
                   "steps": [], "created_at": STAMP, "inputs": body["inputs"], "mission_id": body.get("mission_id")}
            self.saved_runs[body["request_id"]] = run
            self.api_get[f"/api/workflow-runs/{run['id']}"] = (200, {"run": run})
        # Model a committed request whose HTTP response was lost once.
        if len(self.requests) == 1:
            route.fulfill(status=503, json={"error": {"code": "UNAVAILABLE", "message": "Receipt unavailable"}})
        else:
            route.fulfill(json={"run": run})

    def start(self):
        self.page.locator("#project-workflows").get_by_role("button", name="Start run", exact=True).click()
        return self.page.locator("#workflow-start")

    def test_project_selection_required_inputs_cancel_and_scoped_retry(self):
        self.open("#/projects/1")
        self.open_project_tab("Workflows")
        expect(self.page).to_have_url("https://krino.test/#/projects/1/workflows")
        expect(self.page.locator("#project-workflows")).not_to_contain_text("Archived workflow")
        dialog = self.start()
        expect(dialog).to_contain_text("Project: Alpha")
        expect(dialog).to_contain_text("Required inputs: topic")
        expect(dialog).to_contain_text("Participants: Engineer")
        expect(dialog).to_contain_text("Decisions: review")
        expect(dialog.get_by_label("Workspace")).to_be_hidden()
        mission = dialog.get_by_label("Link evidence to mission")
        expect(mission.locator("option")).to_have_text(["No linked mission", "T-21 · Alpha mission"])
        dialog.get_by_label("Inputs").fill('{"topic":"cancelled draft"}')
        dialog.get_by_role("button", name="Close").click()
        self.assertEqual(self.requests, [], "Cancel must not start a workflow")

        dialog = self.start()
        dialog.get_by_label("Link evidence to mission").select_option("21")
        dialog.get_by_label("Inputs").fill('{"topic":"alpha"}')
        dialog.get_by_role("button", name="Start", exact=True).click()
        expect(self.page.locator("#toasts")).to_contain_text("Receipt unavailable")
        first = copy.deepcopy(self.requests[0])
        self.assertEqual((first["workspace"], first["mission_id"], first["inputs"], first["revision"]),
                         (self.one, 21, {"topic": "alpha"}, 1))
        dialog.get_by_role("button", name="Close").click()
        self.page.evaluate("location.hash = '#/projects/2/workflows'")
        expect(self.page.locator("#project-head")).to_contain_text("Beta")
        dialog = self.start()
        expect(dialog.get_by_label("Workspace")).to_have_value(self.two)
        expect(dialog.get_by_label("Workspace")).to_be_hidden()
        expect(dialog.get_by_label("Inputs")).to_have_value("{}")
        expect(dialog.get_by_label("Link evidence to mission").locator("option")).to_have_text(
            ["No linked mission", "T-24 · Beta mission"])
        expect(dialog).not_to_contain_text("Pending request")
        dialog.get_by_label("Inputs").fill('{"topic":"beta"}')
        dialog.get_by_role("button", name="Close").click()
        self.page.evaluate("location.hash = '#/projects/1/workflows'")
        expect(self.page.locator("#project-head")).to_contain_text("Alpha")
        dialog = self.start()
        expect(dialog).to_contain_text("Pending request")
        expect(dialog.get_by_label("Link evidence to mission")).to_have_value("21")
        dialog.get_by_label("Inputs").fill('{"topic":"changed"}')
        dialog.get_by_role("button", name="Start", exact=True).click()
        expect(self.page).to_have_url("https://krino.test/#/workflow-run/run-1")
        self.assertEqual(self.requests, [first, first])
        self.assertEqual(len(self.saved_runs), 1)

    def test_old_run_reopens_after_reload_and_edit_preserves_v2_inputs(self):
        self.open("#/projects/1/workflows")
        dialog = self.start()
        dialog.get_by_label("Inputs").fill('{"topic":"first"}')
        dialog.get_by_role("button", name="Start", exact=True).click()
        expect(self.page.locator("#toasts")).to_contain_text("Receipt unavailable")
        dialog.get_by_role("button", name="Start", exact=True).click()
        expect(self.page).to_have_url("https://krino.test/#/workflow-run/run-1")
        original = copy.deepcopy(next(iter(self.saved_runs.values())))
        self.page.evaluate("location.hash = '#/projects/1/workflows'")
        history = self.page.locator("#project-workflow-runs")
        expect(history).to_contain_text("Revision 1")
        self.page.locator("#project-workflows").get_by_role("button", name="Edit workflow").click()
        editor = self.page.locator("#workflow-editor")
        editor.get_by_label("Description").fill("Next version")
        editor.get_by_role("button", name="Save workflow").click()
        expect(editor).not_to_be_visible()
        saved = self.bodies["/api/workflows/wf1"]
        self.assertEqual(saved["definition"]["input_schema"], self.wf["definition"]["input_schema"])
        self.assertEqual(saved["definition"]["version"], 2)
        self.assertEqual(saved["revision"], 1)
        self.wf.update(revision=2, description=saved["description"], definition=saved["definition"])
        self.page.reload()
        expect(self.page.locator("#project-workflows")).to_contain_text("Revision 2")
        expect(history).to_contain_text("Revision 1")
        history.get_by_role("link", name="Run 1").click()
        expect(self.page).to_have_url("https://krino.test/#/workflow-run/run-1")
        self.assertEqual(next(iter(self.saved_runs.values())), original)
        self.assertEqual(original["definition_revision"], 1)
        self.page.evaluate("location.hash = '#/projects/2/workflows'")
        expect(history).to_contain_text("No runs in this project yet.")
        self.assertNotIn('run-1', history.inner_html())
        self.assertIn(1, self.history_scopes)
        self.assertIn(2, self.history_scopes)

    def test_project_run_history_shows_more_past_one_hundred_runs(self):
        from urllib.parse import parse_qs
        runs = [{"id": f"p{i}", "workflow_id": "wf1", "run_number": i, "definition_revision": 1, "status": "done",
                 "workspace_id": 1, "workspace": self.one, "steps": [], "created_at": STAMP} for i in range(1, 121)]
        offsets = []

        def paged(route):
            query = parse_qs(urlsplit(route.request.url).query)
            ordered = sorted((r for r in runs if r["workspace_id"] == int(query["project_id"][0])),
                             key=lambda r: -r["run_number"])
            offset = int(query.get("offset", ["0"])[0])
            limit = int(query.get("limit", ["100"])[0])
            page = ordered[offset:offset + limit]
            offsets.append(offset)
            more = offset + limit < len(ordered)
            route.fulfill(json={"workflow_runs": page, "next_offset": offset + len(page) if more else None})

        self.page.route("**/api/workflow-runs?*", paged)
        self.open("#/projects/1/workflows")
        history = self.page.locator("#project-workflow-runs")
        expect(history.get_by_role("link", name="Run 120", exact=True)).to_be_visible()
        expect(history.get_by_role("link")).to_have_count(100)
        history.get_by_role("button", name="Show more", exact=True).click()
        expect(history.get_by_role("link")).to_have_count(120)
        expect(history.get_by_role("link", name="Run 1", exact=True)).to_be_visible()
        expect(history.get_by_role("button", name="Show more")).to_have_count(0)
        self.assertEqual(offsets[:2], [0, 100])

    def test_project_run_history_show_more_skips_a_run_already_listed(self):
        from urllib.parse import parse_qs
        runs = [{"id": f"p{i}", "workflow_id": "wf1", "run_number": i, "definition_revision": 1, "status": "done",
                 "workspace_id": 1, "workspace": self.one, "steps": [], "created_at": STAMP} for i in range(1, 122)]
        requests = []

        def paged(route):
            query = parse_qs(urlsplit(route.request.url).query)
            # Run 121 starts after the first page is listed, so the next page starts one run further on.
            newest = 121 if requests else 120
            ordered = sorted((r for r in runs if r["workspace_id"] == int(query["project_id"][0]) and r["run_number"] <= newest),
                             key=lambda r: -r["run_number"])
            offset = int(query.get("offset", ["0"])[0])
            limit = int(query.get("limit", ["100"])[0])
            page = ordered[offset:offset + limit]
            requests.append(offset)
            more = offset + limit < len(ordered)
            route.fulfill(json={"workflow_runs": page, "next_offset": offset + len(page) if more else None})

        self.page.route("**/api/workflow-runs?*", paged)
        self.open("#/projects/1/workflows")
        history = self.page.locator("#project-workflow-runs")
        expect(history.get_by_role("link")).to_have_count(100)
        history.get_by_role("button", name="Show more", exact=True).click()
        expect(history.get_by_role("link")).to_have_count(120)
        expect(history.get_by_role("link", name="Run 21", exact=True)).to_have_count(1)



class ProjectOverviewTests(WorkbenchHarness):
    """The project overview: a Needs you strip, then every mission exactly once."""

    FOLDER = "C:\\w"

    def task(self, tid, status, **extra):
        base = {"id": tid, "code": f"T-{tid}", "title": f"Mission {tid}", "status": status, "workspace": self.FOLDER,
                "ready": status == "open", "waiting_on": [], "parent_id": None, "owner_session": None, "auto": False,
                "reviewed": False, "criteria": [], "latest_verdict": None, "agent_id": "coder", "agent_name": "Coder",
                "tool": "copilot", "model": "gpt-5.1", "brief": f"Brief {tid}", "updated_at": STAMP}
        was_accepted = extra.pop("was_accepted", False)
        task = {**base, **extra}
        if "acceptance" not in task:
            task["acceptance"] = self.projection(task, was_accepted)
        return task

    @staticmethod
    def projection(task, was_accepted=False):
        """The `acceptance` object the server sends on every task (#91). The UI only reads it; this fixture stands in for the server."""
        verdict = task.get("latest_verdict")
        criteria = bool(task.get("criteria"))
        accepted = task["status"] == "done" and bool(task.get("reviewed")) and (not criteria or (verdict or {}).get("verdict") == "achieved")
        outcome = {"result": task.get("result"), "outcome": task.get("outcome"), "verdict_id": None, "accepted_by": "Pat",
                   "accepted_at": STAMP, "reopened_at": None, "ended_reason": None, "legacy": False}
        reopened = not accepted and was_accepted  # the server only reports a reopen after a real earlier acceptance
        return {"accepted": accepted, "accepted_by": "Pat" if accepted else None, "accepted_at": STAMP if accepted else None,
                "accepted_outcome": outcome if accepted else None, "latest_verdict": verdict, "reopened": reopened,
                "earlier_accepted_outcome": {**outcome, "reopened_at": STAMP, "ended_reason": "reopened"} if reopened else None,
                "attempt_count": 1 if task["status"] in ("active", "done") else 0, "history_count": 1 if accepted or reopened else 0,
                "latest_attempt": None}

    def setUp(self):
        super().setUp()
        verdict = {"verdict": "achieved", "evaluator": "Pat", "decided_at": STAMP, "per_criterion": [],
                   "evidence_artifact_versions": [{"criterion_id": "C1", "artifact_id": "a1", "version": "1"}]}
        crit = [{"id": "C1", "text": "The report is published"}]
        self.missions = [
            self.task(1, "active", owner_session="s-a", done_when="Report drafted", note="Outline saved"),
            self.task(2, "open", auto=True),
            self.task(3, "open", ready=False, waiting_on=[2]),
            self.task(4, "open", agent_id=None, agent_name=None),
            self.task(5, "open"),
            self.task(6, "done", result="Draft report attached.\nSecond line", done_when="A report"),
            self.task(7, "done", reviewed=True, criteria=crit, latest_verdict=verdict, outcome="Published at /reports/7"),
            self.task(8, "done", reviewed=True, criteria=crit, result="Done, but nobody recorded a verdict"),
            self.task(9, "cancelled"),
            self.task(10, "active", parent_id=1, owner_session="s-a"),
            self.task(11, "active", owner_session="s-a", criteria=crit, latest_verdict=verdict, was_accepted=True),
            self.task(12, "open", owner_kind="person", assigned_to="Ada", agent_id=None, agent_name=None),
            self.task(13, "active", workflow_step_run_id=5, owner_session="s-a"),
            self.task(14, "blocked"),
            self.task(15, "active", owner_session="s-gone"),
            self.task(16, "active", owner_session="s-b"),
            # Reopened: open again, with the earlier achieved verdict still on record.
            self.task(17, "open", criteria=crit, latest_verdict=verdict, was_accepted=True),
            # A finished part stays inside its parent, which keeps its own section (an active root cannot be accepted).
            self.task(18, "active", owner_session="s-a"),
            self.task(19, "done", parent_id=18, result="Part done"),
            self.task(21, "active", parent_id=18, owner_session="s-a")]
        self.run = {"run_id": "run-1", "title": "Reviewed launch plan", "status": "gate", "stage": "decision",
                    "lead": "coder", "reviewer": "coder", "done_when": "Plan approved", "updated_at": STAMP, "current_task_id": 20}
        self.missions.append(self.task(20, "done", workflow_step_run_id=9, reviewed_mission=self.run))
        self.desk["agents"].append({"id": "coder", "name": "Coder", "role": "Engineer"})
        self.desk["sessions"] += [
            {"id": "s-a", "agent_id": "coder", "agent_name": "Coder", "state": "running", "activity": "Drafting the report", "workspace": self.FOLDER},
            {"id": "s-b", "agent_id": "coder", "agent_name": "Coder", "state": "needs_you", "activity": "Asked which format", "workspace": self.FOLDER}]
        self.desk["tasks"] = self.missions + [self.task(30, "active", workspace="C:\\other")]
        self.desk["workspaces"].append({"id": 2, "name": "Other", "path": "C:\\other"})
        self.desk["needs_you"] = []
        self.desk["grouped_needs"] = []
        self.project = {"id": 1, "path": self.FOLDER, "name": "W", "missions_open": 5, "working": 2}
        self.api_get["/api/projects/1"] = (200, {"project": self.project, "missions": self.missions})

    def overview(self):
        return self.page.locator("#project-overview")

    def keys(self, section):
        found = self.page.locator(f'#project-overview [data-ov-section="{section}"]')
        return sorted(e.get_attribute("data-ov-item") for e in found.all())

    def test_every_mission_appears_in_exactly_one_section_by_its_real_state(self):
        self.open("#/projects/1")
        expect(self.overview().locator("[data-ov-item]").first).to_be_attached()
        self.assertEqual(self.keys("active"), ["task:1", "task:11", "task:16", "task:18"])
        expect(self.overview().locator('[data-ov-item="task:18"] .row-title')).to_contain_text("Mission 18")
        self.assertEqual(self.keys("planned"), ["task:12", "task:14", "task:15", "task:17", "task:2", "task:3", "task:4", "task:5"])
        # A result with no review yet, a declared-criteria mission without a verdict, and a reviewed run's decision.
        self.assertEqual(self.keys("review"), ["run:run-1", "task:6", "task:8"])
        # Only a verdict row (or, with no criteria declared, the operator's own accept) means accepted.
        self.assertEqual(self.keys("accepted"), ["task:7"])
        every = [e.get_attribute("data-ov-item") for e in self.overview().locator("[data-ov-item]").all()]
        self.assertEqual(len(every), len(set(every)))
        # A child task, a workflow step and a cancelled mission are not items of their own.
        for hidden in ("task:9", "task:10", "task:13", "task:19", "task:20", "task:21", "task:30"):
            self.assertNotIn(hidden, every)
        expect(self.overview().locator(".ov-cancelled")).to_contain_text("1 cancelled mission")
        for section, count in {"needs": 1, "active": 3, "planned": 8, "review": 3, "accepted": 1}.items():
            expect(self.overview().locator(f'[data-ov-count="{section}"]')).to_have_text(str(count))

    def test_planned_rows_say_exactly_which_state_applies(self):
        self.open("#/projects/1")
        found = self.page.locator('#project-overview [data-ov-section="planned"]')
        expect(found).to_have_count(8)
        states = {e.get_attribute("data-ov-item"): e.get_attribute("data-planned-state") for e in found.all()}
        self.assertEqual(states, {"task:2": "queued", "task:3": "blocked", "task:4": "unassigned", "task:5": "not started",
                                  "task:12": "not started", "task:14": "blocked", "task:15": "blocked", "task:17": "not started"})
        expect(self.overview().locator('[data-ov-item="task:17"] .row-title')).to_contain_text("Mission 17")
        expect(self.overview().locator('[data-ov-item="task:3"]')).to_contain_text("waits on T-2")
        expect(self.overview().locator('[data-ov-item="task:4"] .row-title')).to_contain_text("Mission 4")
        expect(self.overview().locator('[data-ov-item="task:4"] [data-ov="who"]')).to_have_text("No one yet")
        expect(self.overview().locator('[data-ov-item="task:15"]')).to_contain_text("stopped before it finished")

    def test_rows_show_who_and_one_line_and_keep_runtime_out(self):
        self.open("#/projects/1")
        active = self.overview().locator('[data-ov-item="task:1"]')
        expect(active.locator('[data-ov="who"]')).to_have_text("Coder")
        expect(active.locator(".row-meta time")).not_to_have_text("")
        # One line: no second line, goal, evidence or progress sentence on an ordinary row.
        expect(active.locator(".row-preview")).to_have_count(0)
        for label in ("Goal:", "Outline saved", "Drafting the report", "Report drafted"):
            self.assertNotIn(label, active.inner_text())
        expect(self.overview().locator('[data-ov-item="task:12"] [data-ov="who"]')).to_have_text("Ada")
        text = self.overview().inner_text().lower()
        for leaked in ("copilot", "gpt-5", "model", "runtime", "machine"):
            self.assertNotIn(leaked, text)

    def test_before_acceptance_and_after_rows_keep_the_same_one_line(self):
        self.open("#/projects/1")
        review = self.overview().locator('[data-ov-item="task:6"]')
        expect(review.locator(".row-title")).to_contain_text("Mission 6")
        expect(review.locator(".row-preview")).to_have_count(0)
        expect(review.locator('[data-ov="evidence"]')).to_have_count(0)
        expect(review.locator('[data-ov="intended"]')).to_have_count(0)
        accepted = self.overview().locator('[data-ov-item="task:7"]')
        expect(accepted.locator(".row-title")).to_contain_text("Mission 7")
        expect(self.overview().locator('[data-ov-group="accepted"] [data-ov-item="task:7"]')).to_have_count(1)
        expect(accepted.locator('[data-ov="accepted"]')).to_have_count(0)
        # A reopened mission is active again; the earlier accepted outcome stays on the item, not on the row.
        reopened = self.overview().locator('[data-ov-item="task:11"]')
        expect(reopened.locator(".row-title")).to_contain_text("Mission 11")
        expect(self.overview().locator('[data-ov-group="active"] [data-ov-item="task:11"]')).to_have_count(1)
        expect(reopened.locator('[data-ov="accepted"]')).to_have_count(0)

    def test_accepted_is_collapsed_and_planned_always_shows_its_count(self):
        self.open("#/projects/1")
        sections = self.overview().locator("details.ov-section")
        planned, accepted = sections.nth(3), sections.nth(4)
        self.assertFalse(accepted.evaluate("(e) => e.open"))
        expect(self.overview().locator('[data-ov-count="accepted"]')).to_have_text("1")
        planned.locator("summary").click()
        self.assertFalse(planned.evaluate("(e) => e.open"))
        expect(self.overview().locator('[data-ov-count="planned"]')).to_have_text("8")
        accepted.locator("summary").click()
        self.assertTrue(accepted.evaluate("(e) => e.open"))
        expect(accepted).to_contain_text("Mission 7")

    def test_project_overview_has_no_strip_and_the_inbox_keeps_this_projects_questions(self):
        next(x for x in self.desk["sessions"] if x["id"] == "s-b")["state"] = "running"  # only Inbox cards count here
        question = {"kind": "questions", "set_id": "q1", "round": 1, "task_id": 1, "code": "T-1", "title": "Which format?",
                    "session_id": "s-a", "created_at": STAMP, "questions": [{"id": "a", "headline": "Which?", "choices": []}]}
        second = {**question, "set_id": "q2", "title": "Which tone?"}
        access = {"kind": "approval", "id": "ap1", "approval_id": "ap1", "decision_id": "d1", "workspace_id": 1, "title": "Read the reports folder"}
        stuck = {"kind": "blocked_mission", "task_id": 14, "code": "T-14", "title": "Mission 14", "reason": "Needs credentials"}
        foreign = {**question, "set_id": "q3", "task_id": 30, "title": "Elsewhere"}
        limit = {"kind": "message_budget", "session_id": "s-a", "used": 1, "limit": 1, "task_id": 1, "title": "Paused"}
        self.desk["needs_you"] = [question, second, access, stuck, foreign, limit]
        del self.desk["grouped_needs"]
        self.open("#/projects/1")
        # The strip is gone: the overview never repeats Inbox cards, and the blocked mission is one Planned row.
        expect(self.overview().locator(".ov-needs")).to_have_count(0)
        self.assertNotIn("Which format?", self.overview().inner_text())
        self.assertIn("task:14", self.keys("planned"))
        # The questions and the access ask stay in the Inbox, scoped to this project by the route.
        self.open("#/inbox?project=1")
        expect(self.page.locator("#project-filter")).to_have_value(self.FOLDER)
        expect(self.page.locator("#needs-list")).to_contain_text("Which format?")
        expect(self.page.locator("#needs-list")).not_to_contain_text("Elsewhere")

    def test_a_project_with_nothing_needing_you_has_no_needs_group(self):
        # T-16's conversation is the only thing waiting on the manager; once it runs again nothing is.
        next(x for x in self.desk["sessions"] if x["id"] == "s-b")["state"] = "running"
        self.open("#/projects/1")
        expect(self.overview().locator('[data-ov-group="needs"]')).to_have_count(0)
        expect(self.overview().locator('[data-ov-group="active"] [data-ov-item="task:16"]')).to_have_count(1)
        expect(self.overview().locator('[data-ov-group="needs"]')).to_have_count(0)

    def test_overview_rows_and_counts_agree_on_what_needs_you(self):
        self.open("#/projects/1")
        # T-16: its conversation waits for the manager, so it is the one Needs you row and the one count.
        expect(self.overview().locator('[data-ov-group="needs"] [data-ov-item="task:16"]')).to_have_count(1)
        expect(self.overview().locator('[data-ov-count="needs"]')).to_have_text("1")
        expect(self.overview().locator('[data-ov-group="active"] [data-ov-item="task:1"]')).to_have_count(1)
        expect(self.overview().locator('[data-ov-group="review"] [data-ov-item="task:6"]')).to_have_count(1)
        # T-15's conversation is gone, so it is not working.
        expect(self.overview().locator('[data-ov-group="active"] [data-ov-item="task:15"]')).to_have_count(0)

    def serve_item(self, task):
        self.api_get[f"/api/tasks/{task['id']}"] = (200, {"task": task, "subtasks": [], "messages": [], "evidence": []})
        self.api_get[f"/api/tasks/{task['id']}/attempts"] = (200, {"task_id": task["id"], "attempt_count": 0, "history": [], "latest_attempt": None, "attempts": []})

    def test_header_counts_match_the_overview_groups(self):
        self.open("#/projects/1")
        expect(self.overview().locator("[data-ov-count]").first).to_be_attached()
        groups = ("needs", "active", "review", "planned")
        counts = {g: int(self.overview().locator(f'[data-ov-count="{g}"]').inner_text()) for g in groups}
        drawn = {g: self.overview().locator(f'[data-ov-group="{g}"] [data-ov-item]').count() for g in groups}
        # T-16 waits on the manager, so it sits in Needs you and not in Working.
        expect(self.overview().locator('[data-ov-group="needs"] [data-ov-item="task:16"]')).to_have_count(1)
        expect(self.overview().locator("details.ov-section").first).to_contain_text("Needs you")
        # Each group pill matches the rows drawn in that group, and the header matches the sum of the groups.
        self.assertEqual(drawn, counts)
        expect(self.page.locator("#ptab-missions-count")).to_have_text(str(sum(drawn.values())))

    def test_another_persons_assignment_never_needs_you_but_the_managers_own_does(self):
        theirs = self.task(12, "open", owner_kind="person", assigned_to="Ada", agent_id=None, agent_name=None)
        mine = self.task(44, "open", owner_kind="person", assigned_to=None, agent_id=None, agent_name=None)
        self.desk["tasks"] = [theirs, mine]
        self.api_get["/api/projects/1"] = (200, {"project": self.project, "missions": [theirs, mine]})
        self.serve_item(theirs)
        self.serve_item(mine)
        self.open("#/projects/1")
        expect(self.overview().locator('[data-ov-group="planned"] [data-ov-item="task:12"]')).to_have_count(1)
        expect(self.overview().locator('[data-ov-group="needs"] [data-ov-item="task:44"]')).to_have_count(1)
        self.open("#/item/12")
        expect(self.page.locator('[data-item="status"]')).to_have_text("Planned")
        self.open("#/item/44")
        expect(self.page.locator('[data-item="status"]')).to_have_text("Needs you")

    def test_a_finished_mission_is_accepted_only_when_the_server_says_so(self):
        done = self.task(40, "done", result="Report", reviewed=False)
        self.assertFalse(done["acceptance"]["accepted"])
        accepted = self.task(41, "done", reviewed=True, result="Report")
        self.assertTrue(accepted["acceptance"]["accepted"])
        self.desk["tasks"] = [done, accepted]
        self.api_get["/api/projects/1"] = (200, {"project": self.project, "missions": [done, accepted]})
        self.open("#/projects/1")
        expect(self.overview().locator('[data-ov-group="review"] [data-ov-item="task:40"]')).to_have_count(1)
        expect(self.overview().locator('[data-ov-group="accepted"] [data-ov-item="task:41"]')).to_have_count(1)

    def test_an_active_mission_is_not_working_when_its_conversation_stopped_or_is_missing(self):
        stopped = self.task(42, "active", owner_session="s-stop")
        nobody = self.task(43, "active", owner_session=None)
        self.desk["sessions"].append({"id": "s-stop", "agent_id": "coder", "agent_name": "Coder", "state": "stopped", "workspace": self.FOLDER})
        self.desk["tasks"] = [stopped, nobody]
        self.api_get["/api/projects/1"] = (200, {"project": self.project, "missions": [stopped, nobody]})
        self.open("#/projects/1")
        for task_id in (42, 43):
            expect(self.overview().locator(f'[data-ov-item="task:{task_id}"] .row-preview')).to_contain_text("stopped before it finished")
            expect(self.overview().locator(f'[data-ov-group="active"] [data-ov-item="task:{task_id}"]')).to_have_count(0)

    def test_inbox_reviewed_but_unaccepted_result_offers_a_fresh_review_only(self):
        reviewed = {"kind": "review", "task_id": 8, "code": "T-8", "title": "Mission 8", "result": "Done, but nobody recorded a verdict",
                    "session_id": None, "reviewed": True, "review_state": "needs_verdict", "project_id": 1}
        fresh = {"kind": "review", "task_id": 6, "code": "T-6", "title": "Mission 6", "result": "Draft report attached.", "session_id": None, "project_id": 1}
        self.desk["needs_you"] = [reviewed, fresh]
        del self.desk["grouped_needs"]
        self.open("#/inbox")
        old = self.page.locator("#needs-list .need-review", has_text="Mission 8")
        expect(old).to_contain_text("no verdict was recorded")
        expect(old.get_by_role("button", name="Review criteria")).to_be_enabled()
        expect(old.get_by_role("button", name="Send back…")).to_have_count(0)
        new = self.page.locator("#needs-list .need-review", has_text="Mission 6")
        expect(new.get_by_role("button", name="Accept")).to_be_enabled()
        expect(new.get_by_role("button", name="Send back…")).to_have_count(1)
        expect(new).not_to_contain_text("no verdict")
        self.assertEqual(self.posts, [])

    def test_inbox_review_card_for_a_reviewed_result_leads_to_a_verdict_that_can_be_recorded(self):
        task = next(t for t in self.missions if t["id"] == 8)
        task["acceptance"] = {"accepted": False, "reopened": False}
        task["done_when"] = "The report is published"
        card = {"kind": "review", "task_id": 8, "code": "T-8", "title": "Mission 8", "result": task["result"],
                "session_id": None, "reviewed": True, "review_state": "needs_verdict", "project_id": 1}
        self.desk["needs_you"] = [card]
        del self.desk["grouped_needs"]
        artifact = {"id": "a8", "name": "report.pdf", "version_no": 1, "sha256": "ab" * 32, "kind": "report"}
        self.api_get["/api/tasks/8"] = (200, {"task": task, "subtasks": [], "messages": [], "evidence": [artifact]})
        self.open("#/inbox")
        self.page.locator("#needs-list .need-review").get_by_role("button", name="Review criteria").click()
        dialog = self.page.locator("#dlg-task")
        dialog.get_by_label("Verdict for C1").select_option("achieved")
        dialog.get_by_label("Evidence for C1").select_option("a8")
        dialog.get_by_role("button", name="Accept mission").click()
        expect(self.page.locator("#toasts")).to_contain_text("Mission accepted")
        self.assertIn(("POST", "/api/missions/8/verdict"), self.posts)
        self.assertEqual(self.bodies["/api/missions/8/verdict"], {
            "verdict": "achieved",
            "per_criterion": [{"criterion_id": "C1", "result": "achieved", "evidence": [{"artifact_id": "a8", "version": "1"}]}]})

    def test_an_explicit_project_id_decides_alone_in_the_strip_and_the_inbox_filter(self):
        next(x for x in self.desk["sessions"] if x["id"] == "s-b")["state"] = "running"  # only Inbox cards count here
        sub = "C:\\w\\sub"
        self.desk["workspaces"] += [{"id": 3, "name": "Sub", "path": sub}]
        self.desk["tasks"].append(self.task(31, "active", workspace=sub))
        def card(title, **extra):
            return {"kind": "attention", "message": title, "created_at": STAMP, **extra}
        self.desk["needs_you"] = [
            # Its task lives under another project's folder, but the server says it belongs to project 1.
            card("Explicit one", task_id=30, project_id=1),
            # A nested project's card also sits under project 1's folder: it is the nested project's only.
            card("Nested sub", task_id=31, project_id=3),
            # Requested project 2 differs from the conversation's project 1: only project 2 gets it.
            {"kind": "approval", "id": "ap1", "approval_id": "ap1", "decision_id": "d1", "session_id": "s-a", "workspace_id": 2,
             "project_id": 2, "title": "Read the other folder"},
            # Without a project_id the old path rule still places it.
            card("Legacy by path", task_id=1),
            card("Elsewhere legacy", task_id=30)]
        del self.desk["grouped_needs"]
        self.open("#/projects/1")
        expect(self.overview().locator(".ov-needs")).to_have_count(0)
        self.page.goto("https://krino.test/#/inbox")
        self.page.locator("#project-filter").select_option(self.FOLDER)
        list_ = self.page.locator("#needs-list")
        expect(list_).to_contain_text("Explicit one")
        expect(list_).to_contain_text("Legacy by path")
        for hidden in ("Nested sub", "Elsewhere legacy"):
            expect(list_).not_to_contain_text(hidden)
        expect(list_.locator(".need-approval")).to_have_count(0)
        self.page.locator("#project-filter").select_option("C:\\other")
        expect(list_.locator(".need-approval")).to_have_count(1)
        expect(list_).not_to_contain_text("Explicit one")
        self.page.locator("#project-filter").select_option(sub)
        expect(list_).to_contain_text("Nested sub")
        expect(list_).not_to_contain_text("Legacy by path")

    def test_inbox_scopes_by_the_project_the_server_names(self):
        mine = {"kind": "attention", "session_id": "nobody", "project_id": 1, "message": "Mine", "created_at": STAMP}
        theirs = {"kind": "attention", "session_id": "nobody", "project_id": 2, "message": "Theirs", "created_at": STAMP}
        loose = {"kind": "attention", "session_id": "nobody", "project_id": None, "message": "Loose", "created_at": STAMP}
        self.desk["needs_you"] = [mine, theirs, loose]
        del self.desk["grouped_needs"]
        self.open("#/projects/1")
        self.page.goto("https://krino.test/#/inbox")
        self.page.locator("#project-filter").select_option(self.FOLDER)
        expect(self.page.locator("#project-filter")).to_have_value(self.FOLDER)
        expect(self.page.locator("#needs-list")).to_contain_text("Mine")
        expect(self.page.locator("#needs-list")).not_to_contain_text("Theirs")
        expect(self.page.locator("#needs-list")).to_contain_text("Loose")

    def scoped_inbox_needs(self):
        self.desk["workspaces"].append({"id": 2, "name": "Second", "path": r"C:\second"})
        self.desk["needs_you"] = [
            {"kind": "attention", "session_id": "nobody", "project_id": 1, "message": "Mine", "created_at": STAMP},
            {"kind": "attention", "session_id": "nobody", "project_id": 2, "message": "Theirs", "created_at": STAMP}]
        del self.desk["grouped_needs"]

    def test_inbox_scope_survives_a_reload_with_the_same_cards_and_label(self):
        self.scoped_inbox_needs()
        self.open("#/inbox")
        self.page.locator("#project-filter").select_option(self.FOLDER)
        expect(self.page).to_have_url(re.compile(r"#/inbox\?project=1$"))
        list_ = self.page.locator("#needs-list")
        expect(list_).to_contain_text("Mine")
        expect(list_).not_to_contain_text("Theirs")
        cards = list_.inner_text()
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        expect(self.page.locator("#project-filter")).to_have_value(self.FOLDER)
        expect(self.page.locator("#project-filter option:checked")).to_have_text("W")
        expect(list_).to_contain_text("Mine")
        expect(list_).not_to_contain_text("Theirs")
        self.assertEqual(list_.inner_text(), cards)

    def test_a_deep_link_with_a_project_opens_the_inbox_scoped(self):
        self.scoped_inbox_needs()
        self.page.goto("https://krino.test/#/inbox?project=1")
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        expect(self.page.locator("#project-filter")).to_have_value(self.FOLDER)
        list_ = self.page.locator("#needs-list")
        expect(list_).to_contain_text("Mine")
        expect(list_).not_to_contain_text("Theirs")

    def test_an_unknown_project_id_in_the_inbox_route_falls_back_to_all_projects(self):
        self.scoped_inbox_needs()
        self.page.goto("https://krino.test/#/inbox?project=99")
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        expect(self.page.locator("#project-filter option:checked")).to_have_text("All projects")
        expect(self.page.locator("#project-filter")).to_have_value("")
        list_ = self.page.locator("#needs-list")
        expect(list_).to_contain_text("Mine")
        expect(list_).to_contain_text("Theirs")
        self.page.locator("#project-filter").select_option(self.FOLDER)
        expect(list_).not_to_contain_text("Theirs")
        self.page.locator("#project-filter").select_option("")
        expect(self.page).to_have_url(re.compile(r"#/inbox\?project=$"))
        expect(list_).to_contain_text("Theirs")

    def test_inbox_questions_from_parallel_agents_on_one_item_share_a_card_and_answer_separately(self):
        def ask(sid, set_id, title):
            return {"kind": "questions", "set_id": set_id, "round": 1, "task_id": 1, "code": "T-1", "title": title, "session_id": sid,
                    "project_id": 1, "created_at": STAMP, "questions": [{"id": "a", "headline": f"{title}?", "choices": []}]}
        cards = [ask("s-a", "qa", "Which format"), ask("s-b", "qb", "Which tone")]
        self.desk["needs_you"] = cards
        self.desk["grouped_needs"] = [{"group_id": "task:1", "kind": "mission", "task_id": 1, "code": "T-1", "title": "Mission 1",
                                       "session_ids": ["s-a", "s-b"], "items": cards,
                                       "checklist": [{"step": 1, "kind": "questions", "ref": "qa", "label": "Answer: Which format?"},
                                                     {"step": 2, "kind": "questions", "ref": "qb", "label": "Answer: Which tone?"}]}]
        self.open("#/inbox")
        group = self.page.locator("#needs-list > .need-group")
        expect(group).to_have_count(1)
        expect(group.locator(".need-checklist li")).to_have_count(2)
        expect(group.locator(".need-questions")).to_have_count(2)
        expect(self.page.locator("#needs-list > .need-questions")).to_have_count(0)

    def question_card(self, headline="Which day?", choices=None, **extra):
        choices = choices if choices is not None else [{"id": "a", "label": "Tuesday", "recommended": True}, {"id": "b", "label": "Friday"}]
        card = {"kind": "questions", "set_id": "qs1", "round": 1, "task_id": 1, "code": "T-1", "title": "Plan", "session_id": "s-a",
                "project_id": 1, "created_at": STAMP,
                "questions": [{"id": "a", "headline": headline, "choices": choices, **extra}]}
        self.desk["needs_you"] = [card]
        self.desk.pop("grouped_needs", None)
        return card

    def test_recommended_option_is_not_a_decision_until_chosen(self):
        self.question_card()
        self.open("#/inbox")
        card = self.page.locator(".need-questions")
        expect(card.locator(".q-progress")).to_have_text("0 of 1 decided")
        expect(card.locator("input[type=radio]:checked")).to_have_count(0)
        expect(card.get_by_role("button", name="Send answers")).to_be_disabled()
        expect(card.locator(".rec")).to_have_text("Recommended")
        card.get_by_label("Tuesday").check()
        expect(card.locator(".q-progress")).to_have_text("1 of 1 decided")
        card.get_by_text("Something else…").click()
        card.get_by_label("Skip for now").check()
        expect(card.locator(".q-progress")).to_have_text("0 of 1 decided, 1 skipped")
        expect(card.locator("label.alt", has_text="Skip for now")).to_have_attribute("title", re.compile("asked again next round"))

    def test_other_answers_sit_behind_something_else_and_stay_distinct(self):
        self.question_card()
        self.open("#/inbox")
        card = self.page.locator(".need-questions")
        expect(card.locator(".rec")).to_have_text("Recommended")
        other = card.locator("details.alts-more")
        expect(other.locator("summary")).to_have_text("Something else…")
        expect(card.get_by_text("Let the agent decide")).to_be_hidden()
        other.locator("summary").click()
        for label in ("Answer in my own words", "Let the agent decide", "Skip for now"):
            expect(card.get_by_text(label, exact=True)).to_be_visible()
        expect(card.get_by_text("Leave to agent")).to_have_count(0)
        expect(card.get_by_text("Own words", exact=True)).to_have_count(0)
        card.get_by_label("Let the agent decide").check()
        expect(card.locator(".q-progress")).to_have_text("1 of 1 decided")
        expect(card.get_by_role("button", name="Send answers")).to_be_enabled()
        card.get_by_label("Skip for now").check()
        expect(card.locator(".q-progress")).to_have_text("0 of 1 decided, 1 skipped")

    def test_inbox_filter_tabs_count_the_cards_each_tab_shows(self):
        question = self.question_card()
        self.desk["needs_you"] = [question, review(8), {"kind": "stalled", "session_id": "asst", "reason": "failed",
                                                        "detail": "Required folder unavailable; cannot run checks.", "created_at": STAMP}]
        self.open("#/inbox")
        tabs = self.page.locator("#needs-filters button")
        counts = []
        for i in range(tabs.count()):
            tabs.nth(i).click()
            shown = tabs.nth(i).locator("[data-filter-count]").inner_text()
            counts.append(shown)
            expect(self.page.locator("#needs-list > .need")).to_have_count(int(shown))
        self.assertEqual(counts, ["3", "1", "1", "0", "1"])

    def test_problem_card_reads_couldnt_finish_with_the_plain_reason(self):
        self.desk["needs_you"] = [{"kind": "stalled", "session_id": "asst", "reason": "failed",
                                   "detail": "Required folder unavailable; cannot run checks.", "created_at": STAMP}]
        self.desk.pop("grouped_needs", None)
        self.open("#/inbox")
        card = self.page.locator(".need-stalled")
        expect(card).to_contain_text("Couldn’t finish: Required folder unavailable; cannot run checks.")
        expect(card.get_by_role("button", name="Retry", exact=True)).to_be_visible()

    def test_a_problem_card_keeps_stop_in_the_overflow_menu(self):
        self.desk["needs_you"] = [{"kind": "stalled", "session_id": "asst", "reason": "failed",
                                   "detail": "Required folder unavailable; cannot run checks.", "created_at": STAMP}]
        self.desk.pop("grouped_needs", None)
        self.open("#/inbox")
        card = self.page.locator(".need-stalled")
        expect(card.locator('[data-decision="destructive"]')).to_have_count(0)
        expect(card.get_by_role("button", name="Stop", exact=True)).to_have_count(0)
        card.locator("details.need-more > summary").click()
        expect(card.locator(".more-list").get_by_role("button", name="Stop", exact=True)).to_be_visible()

    def test_a_bare_exit_code_says_the_agent_stopped_and_keeps_the_code_under_details(self):
        self.desk["needs_you"] = [{"kind": "stalled", "session_id": "asst", "reason": "failed",
                                   "detail": "Exited with code 1", "created_at": STAMP}]
        self.desk.pop("grouped_needs", None)
        self.open("#/inbox")
        card = self.page.locator(".need-stalled")
        expect(card).to_contain_text("Couldn’t finish: The agent stopped before finishing")
        expect(card.get_by_text("Exited with code 1")).to_be_hidden()
        card.locator("summary", has_text="Details").click()
        expect(card.get_by_text("Exited with code 1")).to_be_visible()

    def test_review_preview_is_four_lines_and_offers_show_more_only_when_clipped(self):
        self.desk["needs_you"] = [review(8)]
        self.desk.pop("grouped_needs", None)
        self.open("#/inbox")
        card = self.page.locator(".need-review")
        expect(card.get_by_role("button", name="Show more")).to_have_count(0)
        # Let the fit measurement run before reading the fade.
        self.page.evaluate("() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)))")
        short = card.locator(".clamp-4")
        expect(short).not_to_have_class(re.compile("clipped"))
        self.assertEqual(short.evaluate("el => getComputedStyle(el, '::after').display"), "none")
        long_text = " ".join(f"Finding {i} has a source and a short explanation." for i in range(40))
        self.desk["needs_you"] = [{**review(8), "result": long_text}]
        self.page.evaluate("async () => { window.__core = await import('/ui/modules/core.js'); __core.pollSoon(); }")
        self.page.wait_for_function("() => __core.desk().needs_you?.[0]?.result?.length > 100")
        clamp = card.locator(".clamp-4")
        expect(card.get_by_role("button", name="Show more")).to_be_visible()
        expect(clamp).to_have_class(re.compile("clipped"))
        self.assertNotEqual(clamp.evaluate("el => getComputedStyle(el, '::after').display"), "none")
        line_px = float(clamp.evaluate("el => parseFloat(getComputedStyle(el).lineHeight)"))
        self.assertLessEqual(clamp.evaluate("el => el.clientHeight"), round(line_px * 4) + 1)
        card.get_by_role("button", name="Show more").click()
        expect(card.get_by_role("button", name="Show less")).to_be_visible()
        # Collapsing again re-measures: the clipped preview gets its fade back.
        card.get_by_role("button", name="Show less").click()
        expect(clamp).to_have_class(re.compile("clipped"))
        self.assertNotEqual(clamp.evaluate("el => getComputedStyle(el, '::after').display"), "none")

    def test_publish_option_only_when_the_question_is_about_publishing(self):
        self.question_card()
        self.open("#/inbox")
        expect(self.page.locator(".need-questions")).to_be_visible()
        expect(self.page.locator(".need-questions label.publish")).to_have_count(0)
        self.question_card(headline="Open a PR for this?", choices=[{"id": "a", "label": "Yes, push the branch"}])
        self.page.reload()
        expect(self.page.locator(".need-questions label.publish")).to_have_count(1)

    def test_settings_defaults_marks_a_missing_or_archived_default_and_still_saves_other_defaults(self):
        self.desk["agents"] += [{"id": "eng", "name": "Engineer", "tool": "copilot"},
                                {"id": "old", "name": "Retired", "tool": "copilot", "archived": True}]
        for stale, shown in (("retired", "retired (unavailable; new jobs use "), ("old", "Retired (archived; new jobs use ")):
            self.desk["settings"]["default_agent"] = stale
            self.open("#/settings/defaults")
            self.page.reload()
            self.bodies.pop("/api/settings", None)
            opt = self.page.locator(f"select[name=default_agent] option[value={stale}]")
            expect(opt).to_contain_text(shown)
            expect(opt).to_contain_text("the first agent, until you choose")
            self.page.locator("#form-defaults input[name=max_agents]").fill("3")
            self.page.locator("#form-defaults").get_by_role("button", name="Save").click()
            self.page.wait_for_timeout(200)
            body = self.bodies["/api/settings"]
            self.assertEqual(body["max_agents"], 3)
            self.assertNotIn("default_agent", body)
            self.page.reload()
            self.bodies.pop("/api/settings", None)
            self.page.locator("#form-defaults input[name=max_agents]").fill("3")
            self.page.locator("select[name=default_agent]").select_option("eng")
            self.page.locator("#form-defaults").get_by_role("button", name="Save").click()
            self.page.wait_for_timeout(200)
            self.assertEqual(self.bodies["/api/settings"].get("default_agent"), "eng")

    def test_publish_is_off_for_a_new_round_despite_a_ticked_earlier_round_and_never_sent_for_ordinary_questions(self):
        self.api_post["/api/questions/qs1/answers"] = {"delivery": "sent"}
        publish = {"headline": "Open a PR for this?", "choices": [{"id": "a", "label": "Yes, push it"}]}
        box = self.page.locator(".need-questions label.publish input")
        drafts = "() => JSON.parse(localStorage.getItem('krino.drafts.v1') || '{}')"
        card = self.question_card(**publish)
        self.open("#/inbox")
        box.check()
        self.page.wait_for_timeout(400)
        self.assertTrue(self.page.evaluate(drafts)["pub:qs1:1"]["v"])
        card["round"] = 2
        self.page.reload()
        self.assertTrue(self.page.evaluate(drafts)["pub:qs1:1"]["v"], "the round 1 draft is kept, not cleared")
        expect(box).to_have_count(1)
        expect(box).not_to_be_checked()
        expect(self.page.locator(".need-questions label.publish")).to_contain_text("contact people")
        self.page.locator(".need-questions").get_by_label("Yes, push it").check()
        self.page.get_by_role("button", name="Send answers").click()
        self.page.wait_for_timeout(200)
        self.assertIs(self.bodies["/api/questions/qs1/answers"]["allow_publish"], False)
        self.bodies.pop("/api/questions/qs1/answers")
        self.question_card(headline="Which day?")
        self.page.add_init_script("localStorage.setItem('krino.drafts.v1', JSON.stringify({'pub:qs1:1': {v: true, t: Date.now()}, 'pub:qs1:start': {v: true, t: Date.now()}}))")
        self.open("#/inbox")
        self.page.reload()
        expect(self.page.locator(".need-questions")).to_be_visible()
        expect(self.page.locator(".need-questions label.publish")).to_have_count(0)
        self.page.locator(".need-questions").get_by_label("Tuesday").check()
        self.page.get_by_role("button", name="Send answers").click()
        self.page.wait_for_timeout(200)
        self.assertIs(self.bodies["/api/questions/qs1/answers"]["allow_publish"], False)

    def test_revoked_connection_is_readable_and_not_actionable(self):
        self.desk["settings"].update(onboarding_state="applied", agent_seeding="starters")
        base = {"auth_kind": "oauth", "repos": [], "workspace_id": 1}
        self.api_get["/api/connections"] = (200, {"connections": [
            {**base, "id": "c1", "display_name": "Old test", "status": "revoked", "last_verified_at": STAMP},
            {**base, "id": "c2", "display_name": "Live one", "status": "active", "last_verified_at": STAMP}]})
        self.api_get["/api/addons"] = (200, {"available": [], "addons": []})
        self.open("#/connections")
        rows = self.page.locator("#connections-list article.card")
        expect(rows).to_have_count(2)
        revoked = rows.filter(has_text="Old test")
        expect(revoked).to_contain_text("Revoked")
        expect(revoked).to_contain_text("Kept as history")
        expect(revoked).not_to_contain_text("[object")
        expect(revoked.get_by_role("button", name="Test")).to_have_count(0)
        expect(revoked.get_by_role("button", name="Edit repos")).to_have_count(0)
        expect(rows.filter(has_text="Live one").get_by_role("button", name="Test")).to_have_count(1)
        expect(rows.filter(has_text="Live one")).not_to_contain_text("[object")

    def test_revoke_that_cannot_reach_github_says_the_grant_must_be_removed_there(self):
        self.desk["settings"].update(onboarding_state="applied", agent_seeding="starters")
        live = {"auth_kind": "oauth", "repos": [], "workspace_id": 1, "id": "c1", "display_name": "Live one",
                "status": "active", "last_verified_at": STAMP}
        self.api_get["/api/connections"] = (200, {"connections": [live]})
        self.api_get["/api/connections/c1"] = (200, {"connection": live, "agents": []})
        self.api_get["/api/addons"] = (200, {"available": [], "addons": []})
        self.api_post["/api/connections/c1"] = {"connection": {**live, "status": "revoked"}, "revoked": True,
                                                "manual_grant_removal": True}
        self.open("#/connections")
        self.page.locator("#connections-list article.card").filter(has_text="Live one").get_by_role("button", name="Details").click()
        self.page.get_by_role("button", name="Revoke").click()
        self.page.get_by_role("button", name="Confirm revoke").click()
        self.page.wait_for_timeout(200)
        self.assertIn(("DELETE", "/api/connections/c1"), self.posts)
        notice = self.page.get_by_role("status")
        expect(notice).to_contain_text("Remove Krino's authorisation on GitHub")
        expect(notice.get_by_role("link", name="GitHub authorised apps")).to_have_attribute(
            "href", "https://github.com/settings/applications")

    def test_revoking_a_github_app_connection_says_to_uninstall_it_on_github(self):
        self.desk["settings"].update(onboarding_state="applied", agent_seeding="starters")
        live = {"auth_kind": "github_app", "repos": [], "workspace_id": 1, "id": "c1", "display_name": "App one",
                "status": "active", "last_verified_at": STAMP}
        self.api_get["/api/connections"] = (200, {"connections": [live]})
        self.api_get["/api/connections/c1"] = (200, {"connection": live, "agents": []})
        self.api_get["/api/addons"] = (200, {"available": [], "addons": []})
        self.api_post["/api/connections/c1"] = {"connection": {**live, "status": "revoked"}, "revoked": True,
                                                "manual_grant_removal": True}
        self.open("#/connections")
        self.page.locator("#connections-list article.card").filter(has_text="App one").get_by_role("button", name="Details").click()
        self.page.get_by_role("button", name="Revoke").click()
        self.page.get_by_role("button", name="Confirm revoke").click()
        self.page.wait_for_timeout(200)
        self.assertIn(("DELETE", "/api/connections/c1"), self.posts)
        notice = self.page.get_by_role("status")
        expect(notice).to_contain_text("The GitHub App is still installed")
        expect(notice).to_contain_text("Uninstall it on GitHub")
        expect(notice.get_by_role("link", name="GitHub installed apps")).to_have_attribute(
            "href", "https://github.com/settings/installations")

    def test_a_private_project_scopes_the_inbox_and_an_empty_project_explains_itself(self):
        folder = "/data/projects/6f1d"
        queued = self.task(40, "open", workspace=folder, auto=True)
        self.desk["workspaces"].append({"id": 7, "name": "Quiet launch", "path": folder, "managed": True})
        self.desk["tasks"].append(queued)
        card = {"kind": "questions", "set_id": "mq", "round": 1, "task_id": 40, "code": "T-40", "title": "Name the launch?",
                "session_id": "s-a", "created_at": STAMP, "questions": [{"id": "a", "headline": "Name?", "choices": []}]}
        self.desk["needs_you"] = [card]
        del self.desk["grouped_needs"]
        self.api_get["/api/projects/7"] = (200, {"project": {"id": 7, "path": folder, "name": "Quiet launch", "managed": True},
                                                  "missions": [queued]})
        self.open("#/projects/7")
        expect(self.overview().locator('[data-ov-item="task:40"]')).to_have_attribute("data-planned-state", "queued")
        self.open("#/inbox?project=7")
        expect(self.page).to_have_url(re.compile(r"#/inbox\?project=7$"))
        expect(self.page.locator("#needs-list")).to_contain_text("Name the launch?")
        expect(self.page.locator("#project-filter option:checked")).to_have_text("Quiet launch")
        self.api_get["/api/projects/1"] = (200, {"project": self.project, "missions": []})
        self.open("#/projects/1")
        expect(self.overview()).to_contain_text("No missions in this project yet.")
        self.assertEqual(self.posts, [])

    def test_attention_and_loose_cards_stay_in_the_inbox(self):
        next(x for x in self.desk["sessions"] if x["id"] == "s-b")["state"] = "running"  # only Inbox cards count here
        attention = {"kind": "attention", "session_id": "s-a", "message": "Come and look", "created_at": STAMP}
        loose = {"kind": "attention", "session_id": "nobody", "message": "Unplaced note", "created_at": STAMP}
        self.desk["needs_you"] = [attention, loose]
        del self.desk["grouped_needs"]
        self.page.goto("https://krino.test/#/inbox")
        expect(self.page.locator("#needs-list")).to_contain_text("Come and look")
        expect(self.page.locator("#needs-list")).to_contain_text("Unplaced note")

    def test_ordinary_workflow_runs_are_rows_exactly_once(self):
        def run(rid, status, **extra):
            return {"id": rid, "workflow_id": "wf1", "workspace_id": 1, "status": status, "inputs": {},
                    "created_at": STAMP, "updated_at": STAMP, **extra}
        self.desk["workflow_runs"] = [
            run("r-run", "running"), run("r-wait", "awaiting_human"), run("r-gate", "gate"), run("r-pend", "pending"), run("r-child", "running", parent_run_id="r-run"),
            run("r-cf", "failed", error="Child broke", parent_run_id="r-done"), run("r-cg", "gate", parent_run_id="r-done"),
            run("r-co", "running", parent_run_id="aged-out"),
            run("r-fail", "failed", error="Step crashed"), run("r-stop", "blocked"), run("r-done", "completed", completed_at=STAMP),
            run("r-cancel", "cancelled"), run("r-other", "running", workspace_id=2),
            run("run-1", "gate"), run("r-evidence", "running", mission_id=6)]
        self.open("#/projects/1")
        self.assertEqual([k for k in self.keys("active") if k.startswith("wfrun:")], ["wfrun:r-co", "wfrun:r-run", "wfrun:r-wait"])
        self.assertEqual([k for k in self.keys("planned") if k.startswith("wfrun:")], ["wfrun:r-cf", "wfrun:r-fail", "wfrun:r-pend", "wfrun:r-stop"])
        self.assertEqual([k for k in self.keys("review") if k.startswith("wfrun:")], ["wfrun:r-cg", "wfrun:r-gate"])
        # A finished process is not an acceptance: it is a quiet note, never under Accepted.
        self.assertEqual([k for k in self.keys("accepted") if k.startswith("wfrun:")], [])
        expect(self.overview().locator(".ov-finished")).to_contain_text("1 workflow run finished")
        self.assertNotIn("Accepted outcome", self.overview().locator(".ov-finished").inner_text())
        expect(self.overview().locator('[data-ov-item="wfrun:r-fail"]')).to_have_attribute("data-planned-state", "failed")
        expect(self.overview().locator('[data-ov-item="wfrun:r-fail"]')).to_contain_text("Failed: Step crashed.")
        expect(self.overview().locator('[data-ov-count="accepted"]')).to_have_text("1")
        every = [e.get_attribute("data-ov-item") for e in self.overview().locator("[data-ov-item]").all()]
        self.assertEqual(len(every), len(set(every)))
        # The reviewed run keeps its single row, a run that is evidence for a mission adds none,
        # and another project's run or a cancelled one never appears.
        self.assertEqual([k for k in every if "run-1" in k], ["run:run-1"])
        for absent in ("wfrun:r-evidence", "wfrun:r-other", "wfrun:r-cancel", "wfrun:r-child", "wfrun:r-done"):
            self.assertNotIn(absent, every)
        expect(self.overview().locator(".ov-cancelled")).to_contain_text("2 cancelled missions")
        expect(self.overview().locator('[data-ov-item="wfrun:r-gate"]')).to_contain_text("Ship it")
        # A chained child starts after its parent finished, so it is a run of its own: here a failed one, one at
        # a gate, and one whose parent has aged out of the desk window. Only a child of a live row rolls up.
        expect(self.overview().locator('[data-ov-item="wfrun:r-cf"]')).to_have_attribute("data-planned-state", "failed")
        expect(self.overview().locator('[data-ov-item="wfrun:r-cf"]')).to_contain_text("Failed: Child broke.")

    def test_children_of_a_finished_or_cancelled_reviewed_run_are_runs_of_their_own(self):
        def reviewed(tid, rid, status):
            body = {"run_id": rid, "title": f"Reviewed {rid}", "status": status, "stage": "decision", "lead": "coder",
                    "reviewer": "coder", "done_when": "Plan approved", "updated_at": STAMP, "current_task_id": tid}
            return self.task(tid, "done", workflow_step_run_id=tid, reviewed_mission=body)
        def run(rid, status, **extra):
            return {"id": rid, "workflow_id": "wf1", "workspace_id": 1, "status": status, "inputs": {},
                    "created_at": STAMP, "updated_at": STAMP, **extra}
        extra = [reviewed(60, "rv-done", "completed"), reviewed(61, "rv-cancel", "cancelled"), reviewed(62, "rv-live", "running")]
        self.missions += extra
        self.desk["tasks"] += extra
        self.desk["workflow_runs"] = [
            run("c-run", "running", parent_run_id="rv-done"), run("c-fail", "failed", error="Child broke", parent_run_id="rv-done"),
            run("c-cancel", "running", parent_run_id="rv-cancel"), run("c-live", "running", parent_run_id="rv-live")]
        self.open("#/projects/1")
        expect(self.overview().locator('[data-ov-item="run:rv-done"]')).to_have_attribute("data-ov-section", "accepted")
        expect(self.overview().locator('[data-ov-item="wfrun:c-run"]')).to_have_attribute("data-ov-section", "active")
        expect(self.overview().locator('[data-ov-item="wfrun:c-fail"]')).to_have_attribute("data-planned-state", "failed")
        expect(self.overview().locator('[data-ov-item="wfrun:c-cancel"]')).to_have_attribute("data-ov-section", "active")
        # A child of a reviewed run that is still live stays inside that run's row.
        expect(self.overview().locator('[data-ov-item="run:rv-live"]')).to_have_attribute("data-ov-section", "active")
        expect(self.overview().locator('[data-ov-item="wfrun:c-live"]')).to_have_count(0)

    def test_a_private_project_inbox_scope_does_not_follow_you_home(self):
        folder = "/data/projects/6f1d"
        queued = self.task(40, "open", workspace=folder, auto=True)
        self.desk["workspaces"].append({"id": 7, "name": "Quiet launch", "path": folder, "managed": True})
        self.desk["tasks"].append(queued)
        self.desk["needs_you"] = [{"kind": "attention", "session_id": "s-a", "workspace_id": 7, "message": "Look", "created_at": STAMP}]
        del self.desk["grouped_needs"]
        self.api_get["/api/projects/7"] = (200, {"project": {"id": 7, "path": folder, "name": "Quiet launch", "managed": True},
                                                  "missions": [queued]})
        self.open("#/projects/7")
        self.open("#/inbox?project=7")
        expect(self.page).to_have_url(re.compile(r"#/inbox\?project=7$"))
        expect(self.page.locator("#project-filter option:checked")).to_have_text("Quiet launch")
        self.page.locator("#rail a.rail-link", has_text="Home").click()
        expect(self.page.locator("#project-filter")).to_have_value("")
        self.assertIsNone(self.page.evaluate("localStorage.getItem('krino.project')"))
        self.page.locator("#btn-new").click()
        dialog = self.page.locator("#dlg-new")
        expect(dialog).to_be_visible()
        self.assertNotIn(folder, dialog.inner_html())
        self.assertNotIn(folder, "".join(self.page.locator("#dlg-new input").evaluate_all("(els) => els.map((e) => e.value)")))
        self.page.keyboard.press("Escape")
        self.page.locator("#rail-inbox").click()
        expect(self.page.locator("#project-filter option:checked")).to_have_text("All projects")

    def test_project_overview_is_one_grouped_list_without_the_flat_list_or_strip(self):
        self.open("#/projects/1")
        expect(self.page.locator("#project-missions")).to_have_count(0)
        expect(self.overview().locator(".ov-needs")).to_have_count(0)
        groups = self.overview().locator("details.ov-section").evaluate_all("(els) => els.map((e) => e.dataset.ovGroup)")
        self.assertEqual(groups, ["needs", "active", "review", "planned", "accepted"])
        titles = self.overview().locator("details.ov-section > summary").all_inner_texts()
        self.assertEqual([t.split()[0] for t in titles], ["Needs", "Working", "Ready", "Planned", "Accepted"])

    def test_mock_data_shows_every_section_so_the_overview_can_be_previewed(self):
        self.page.goto("https://krino.test/?mock=1#/projects/2")
        overview = self.overview()
        expect(overview.locator("[data-ov-item]").first).to_be_attached()
        for section in ("active", "planned", "review", "accepted"):
            self.assertGreater(overview.locator(f"[data-ov-section=\"{section}\"]").count(), 0, section)
        expect(overview.locator("[data-ov-item=\"task:14\"]")).to_have_count(1)


    # ---- manager UX QA fixes ----

    def test_a_project_route_puts_the_global_scope_on_that_project(self):
        self.page.add_init_script("localStorage.setItem('krino.project', JSON.stringify('C:\\\\other'))")
        self.open("#/projects/1")
        expect(self.page.locator("#project-filter")).to_have_value(self.FOLDER)

    def test_an_item_route_puts_the_global_scope_on_its_project(self):
        self.api_get["/api/tasks/1"] = (200, {"task": self.missions[0], "subtasks": [], "messages": [], "evidence": []})
        self.api_get["/api/tasks/1/attempts"] = (200, {"task_id": 1, "attempt_count": 0, "attempts": [], "history": [], "latest_attempt": None})
        self.page.add_init_script("localStorage.setItem('krino.project', JSON.stringify('C:\\\\other'))")
        self.open("#/item/1")
        expect(self.page.locator("#project-filter")).to_have_value(self.FOLDER)

    def test_the_overview_never_renders_the_text_null(self):
        self.open("#/projects/1")
        expect(self.overview().locator("[data-ov-item]").first).to_be_attached()
        self.assertNotIn("null", self.overview().inner_text())

    def test_a_tool_name_is_never_shown_as_progress(self):
        next(s for s in self.desk["sessions"] if s["id"] == "s-a")["activity"] = "read"
        self.open("#/projects/1")
        expect(self.overview().locator('[data-ov-item="task:1"] .row-title')).to_contain_text("Mission 1")
        self.assertNotIn("Read.", self.overview().inner_text())

    def test_new_mission_in_a_private_project_hides_the_internal_folder(self):
        self._two_private_projects()
        self.open("#/projects/7")
        expect(self.page.locator("#project-head")).to_be_visible()
        self.page.locator("#project-head").get_by_role("button", name="New mission").click()
        expect(self.page.locator("#dlg-new")).to_be_visible()
        self.assertFalse(self.page.locator("#nw-project").evaluate("(e) => e.open"))
        expect(self.page.locator("#nw-ws")).not_to_be_visible()

    def test_a_reopened_mission_with_a_result_to_review(self):
        crit = [{"id": "C1", "text": "Published"}]
        t = self.task(22, "done", was_accepted=True, result="Draft v2 is ready for you.", outcome="completed", criteria=crit)
        self.desk["tasks"] = [t]
        self.api_get["/api/projects/1"] = (200, {"project": self.project, "missions": [t]})
        self.open("#/projects/1")
        expect(self.page.locator("#ptab-missions-count")).to_have_text("1")
        expect(self.overview().locator('[data-ov-section="review"]')).to_have_count(1)
        expect(self.overview().locator('[data-ov-item="task:22"] .row-title')).to_contain_text("Mission 22")
        expect(self.overview().locator("details.ov-section").last).to_contain_text("No current accepted result")
        self.assertNotIn("Nothing has been accepted yet", self.overview().inner_text())
        expect(self.overview().locator('[data-ov-group="review"] [data-ov-item="task:22"]')).to_have_count(1)

    def test_an_active_item_whose_conversation_is_not_loaded_yet_is_starting(self):
        import datetime
        now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        t = self.task(23, "active", owner_session="s-not-loaded", updated_at=now)
        self.desk["tasks"] = [t]
        self.api_get["/api/projects/1"] = (200, {"project": self.project, "missions": [t]})
        self.open("#/projects/1")
        expect(self.overview().locator('[data-ov-item="task:23"] .row-title')).to_contain_text("Mission 23")
        self.assertNotIn("stopped before it finished", self.overview().inner_text())


    def test_a_session_route_puts_the_scope_on_the_session_project_but_the_assistant_stays_global(self):
        self.page.add_init_script("localStorage.setItem('krino.project', JSON.stringify('C:\\\\other'))")
        self.open("#/assistant")
        expect(self.page.locator("#scope")).to_be_hidden()
        self.open("#/session/s-a")
        expect(self.page.locator("#project-filter")).to_have_value(self.FOLDER)

    def _two_private_projects(self):
        a, b = "/data/projects/aaaa", "/data/projects/bbbb"
        self.desk["workspaces"] += [{"id": 7, "name": "Alpha", "path": a, "managed": True}, {"id": 8, "name": "Beta", "path": b, "managed": True}]
        item = self.task(41, "done", workspace=b, result="Beta result")
        self.desk["tasks"].append(item)
        self.desk["needs_you"] = [
            {"kind": "attention", "session_id": "s-a", "workspace_id": 7, "project_id": 7, "message": "ALPHA QUESTION", "created_at": STAMP},
            {"kind": "attention", "session_id": "s-a", "workspace_id": 8, "project_id": 8, "message": "BETA QUESTION", "created_at": STAMP}]
        del self.desk["grouped_needs"]
        self.api_get["/api/projects/7"] = (200, {"project": {"id": 7, "path": a, "name": "Alpha", "managed": True}, "missions": []})
        self.api_get["/api/tasks/41"] = (200, {"task": item, "subtasks": [], "messages": [], "evidence": []})
        self.api_get["/api/tasks/41/attempts"] = (200, {"task_id": 41, "attempt_count": 1, "attempts": [], "history": [], "latest_attempt": None})

    def _review_lands_in_beta(self):
        link = self.page.get_by_role("link", name="Review and decide in the Inbox")
        link.click()
        expect(self.page).to_have_url(re.compile(r"#/inbox\?project=8$"))
        expect(self.page.locator("#project-filter option:checked")).to_have_text("Beta")
        expect(self.page.locator("#needs-list")).to_contain_text("BETA QUESTION")
        expect(self.page.locator("#needs-list")).not_to_contain_text("ALPHA QUESTION")

    def test_review_from_an_item_opens_that_projects_inbox_not_the_previous_one(self):
        self._two_private_projects()
        self.open("#/projects/7")
        self.page.evaluate("location.hash = '#/item/41'")
        self._review_lands_in_beta()

    def test_review_from_an_item_still_lands_in_its_project_after_a_reload(self):
        self._two_private_projects()
        self.open("#/projects/7")
        self.page.evaluate("location.hash = '#/item/41'")
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        self._review_lands_in_beta()

    def test_leaving_the_item_for_the_rail_inbox_keeps_the_earlier_scope(self):
        self._two_private_projects()
        self.open("#/item/41")
        expect(self.page.locator("#project-filter option:checked")).to_have_text("Beta")
        self.page.locator("#rail-inbox").click()
        expect(self.page.locator("#project-filter")).to_have_value("")

    def test_the_project_list_and_detail_agree_on_open_missions(self):
        t = self.task(22, "done", was_accepted=True, result="Draft v2 is ready.", criteria=[{"id": "C1", "text": "x"}])
        self.desk["tasks"] = [t]
        self.api_get["/api/projects"] = (200, {"projects": [{**self.project, "missions_open": 0}]})
        self.api_get["/api/projects/1"] = (200, {"project": {**self.project, "missions_open": 0}, "missions": [t]})
        self.open("#/projects")
        expect(self.page.locator('[data-project-card="1"] .project-counts')).to_contain_text("1 open item")
        self.open("#/projects/1")
        expect(self.page.locator("#ptab-missions-count")).to_have_text("1")
        expect(self.overview().locator('[data-ov-group="review"] [data-ov-item="task:22"]')).to_have_count(1)

    def test_a_folder_project_keeps_its_folder_row_in_new_mission(self):
        self.open("#/projects/1")
        self.page.locator("#project-head").get_by_role("button", name="New mission").click()
        expect(self.page.locator("#dlg-new")).to_be_visible()
        self.assertTrue(self.page.locator("#nw-project").evaluate("(e) => e.open"))

    def test_new_mission_from_a_selected_project_names_the_project_instead_of_a_disabled_path(self):
        for width in (1440, 390):
            self.page.set_viewport_size({"width": width, "height": 844})
            self.open("#/projects/1")
            self.page.locator("#project-head").get_by_role("button", name="New mission").click()
            expect(self.page.locator("#dlg-new")).to_be_visible()
            expect(self.page.locator("#nw-ws")).to_be_disabled()
            expect(self.page.locator("#nw-ws")).to_be_hidden()
            expect(self.page.locator("#nw-ws")).to_have_value(self.FOLDER)
            expect(self.page.locator("#nw-project-name")).to_be_visible()
            expect(self.page.locator("#nw-project-name")).to_have_text("W")
            self.page.keyboard.press("Escape")


    def test_project_card_refreshes_when_a_conversation_changes_state(self):
        self.api_get["/api/projects"] = (200, {"projects": [self.project]})
        self.open("#/projects")
        card = self.page.locator('[data-project-card="1"]')
        # Tasks 1, 11 and 18 are working on s-a; 16 waits on the manager (s-b needs you), so it is not working.
        expect(card.locator(".project-counts")).to_contain_text("3 working")
        for session in self.desk["sessions"]:
            if session["id"] == "s-a":
                session["state"] = "stopped"
        self.page.evaluate("async () => { window.__core = await import('/ui/modules/core.js'); __core.pollSoon(); }")
        self.page.wait_for_function("() => __core.desk().sessions.find((s) => s.id === 's-a').state === 'stopped'")
        expect(card.locator(".project-counts")).to_contain_text("0 working")

    def test_header_counts_and_overview_rows_describe_the_same_items(self):
        self.desk["workflow_runs"] = [{"id": "run-9", "workspace_id": 1, "workflow_id": "wf1", "status": "running",
                                       "updated_at": STAMP, "inputs": {"title": "Nightly sync"}}]
        self.open("#/projects/1")
        expect(self.overview().locator("[data-ov-item]").first).to_be_attached()
        expect(self.overview()).to_contain_text("Nightly sync")
        open_rows = self.page.locator('#project-overview [data-ov-item]:not([data-ov-section="accepted"])').count()
        active_rows = self.page.locator('#project-overview [data-ov-group="active"] [data-ov-item]').count()
        head = self.page.locator("#ptab-missions-count")
        expect(head).to_have_text(str(open_rows))
        expect(self.overview().locator('[data-ov-count="active"]')).to_have_text(str(active_rows))

class ProjectHeaderTabsTests(ProjectOverviewTests):
    """The project page header, the More menu and one-line mission rows (spec 4.3)."""

    # Reuse the overview fixture without running its tests a second time.
    for _name in [n for n in dir(ProjectOverviewTests) if n.startswith("test_")]:
        locals()[_name] = None
    del _name

    def test_header_has_no_card_and_offers_new_mission(self):
        self.open("#/projects/1")
        head = self.page.locator("#project-head .project-head")
        expect(head).to_have_count(1)
        self.assertEqual(head.evaluate("(e) => e.tagName"), "DIV")
        self.assertFalse(head.evaluate("(e) => e.classList.contains('card')"))
        expect(head.locator("h1")).to_have_text("W")
        expect(head.get_by_role("button", name="New mission")).to_be_visible()
        # Folder and directory grants are not in the header; they live under Settings.
        expect(head.locator(".project-counts, .project-tech, .project-folder")).to_have_count(0)

    def test_more_menu_holds_the_four_secondary_tabs(self):
        self.open("#/projects/1")
        expect(self.page.locator("#project-tabs > [role=tab]")).to_have_count(3)
        expect(self.page.locator("#project-tabs > [role=tab]").nth(0)).to_contain_text("Missions")
        menu = self.page.locator("#project-more-menu")
        expect(menu).to_be_hidden()
        expect(self.page.locator("#project-more-toggle")).to_have_attribute("aria-expanded", "false")
        self.page.locator("#project-more-toggle").click()
        expect(menu).to_be_visible()
        expect(menu.get_by_role("tab")).to_have_text(["Channel", "Routines", "Memory", "Workflows"])
        self.page.keyboard.press("Escape")
        expect(menu).to_be_hidden()
        self.open_project_tab("Memory")
        expect(self.page.locator("#ppanel-memory")).to_be_visible()
        expect(self.page.locator("#project-more-toggle")).to_have_class(re.compile("\\bon\\b"))
        self.assertEqual(self.page.locator("#project-tabs [role=tab][aria-selected=true]").count(), 1)

    def test_a_mission_row_is_one_line_with_dot_code_title_and_who_and_time(self):
        self.open("#/projects/1")
        row = self.overview().locator('[data-ov-item="task:1"]')
        expect(row).to_have_class(re.compile("list-row"))
        expect(row.locator(".sdot.sdot-working")).to_have_count(1)
        expect(row.locator(".row-title")).to_contain_text("T-1")
        expect(row.locator(".row-title")).to_contain_text("Mission 1")
        expect(row.locator(".row-meta")).to_contain_text("Coder")
        expect(row.locator(".row-meta time")).not_to_have_text("")
        expect(row.locator(".row-preview")).to_have_count(0)
        for label in ("Goal:", "Waiting for your answer", "Outline saved", "Brief 1"):
            self.assertNotIn(label, row.inner_text())
        # A blocked mission keeps its one quiet second line, because the reason is the point.
        blocked = self.overview().locator('[data-ov-item="task:3"]')
        expect(blocked.locator(".row-preview")).to_contain_text("waits on T-2")

    def test_settings_tab_holds_the_folder_and_directory_grants(self):
        self.project["allowed_dirs"] = ["C:\\extra"]
        self.open("#/projects/1")
        self.open_project_tab("Settings")
        expect(self.page.locator("#ppanel-settings")).to_be_visible()
        expect(self.page.locator("#project-settings .project-folder")).to_contain_text(self.FOLDER)
        expect(self.page.locator("#project-head")).not_to_contain_text(self.FOLDER)
        self.page.get_by_text("Directory grants", exact=True).click()
        grants = self.page.get_by_label("Allowed extra directories", exact=True)
        expect(grants).to_have_value("C:\\extra")
        grants.fill("C:\\one\nC:\\two")
        with self.page.expect_request(lambda r: r.method == "POST" and r.url.endswith("/api/projects")) as sent:
            self.page.get_by_role("button", name="Save directories", exact=True).click()
        self.assertEqual(sent.value.post_data_json, {"path": self.FOLDER, "allowed_dirs": ["C:\\one", "C:\\two"]})

    def test_arrow_keys_cross_only_the_visible_tabs_and_more(self):
        self.open("#/projects/1")
        tabs = self.page.locator("#project-tabs > [role=tab]")
        toggle = self.page.locator("#project-more-toggle")
        tabs.nth(0).focus()
        self.page.keyboard.press("ArrowRight")
        expect(tabs.nth(1)).to_be_focused()
        expect(tabs.nth(1)).to_have_attribute("aria-selected", "true")
        self.page.keyboard.press("ArrowRight")
        expect(tabs.nth(2)).to_be_focused()
        self.page.keyboard.press("ArrowRight")
        expect(toggle).to_be_focused()
        expect(self.page.locator("#project-more-menu")).to_be_hidden()
        self.page.keyboard.press("ArrowRight")
        expect(tabs.nth(0)).to_be_focused()
        expect(tabs.nth(0)).to_have_attribute("aria-selected", "true")
        self.page.keyboard.press("ArrowLeft")
        expect(toggle).to_be_focused()

    def test_more_menu_items_take_tab_and_arrows_and_escape_returns_to_more(self):
        self.open("#/projects/1")
        menu = self.page.locator("#project-more-menu")
        toggle = self.page.locator("#project-more-toggle")
        toggle.focus()
        self.page.keyboard.press("Enter")
        expect(menu).to_be_visible()
        expect(toggle).to_have_attribute("aria-expanded", "true")
        self.page.keyboard.press("Tab")
        expect(menu.get_by_role("tab", name="Channel", exact=True)).to_be_focused()
        self.page.keyboard.press("ArrowDown")
        routines = menu.get_by_role("tab", name="Routines", exact=True)
        expect(routines).to_be_focused()
        self.page.keyboard.press("End")
        workflows = menu.get_by_role("tab", name="Workflows", exact=True)
        expect(workflows).to_be_focused()
        self.page.keyboard.press("ArrowUp")
        expect(menu.get_by_role("tab", name="Memory", exact=True)).to_be_focused()
        self.page.keyboard.press("ArrowDown")
        expect(workflows).to_be_focused()
        self.page.keyboard.press("Enter")
        expect(menu).to_be_hidden()
        expect(self.page.locator("#ptab-workflows")).to_have_attribute("aria-selected", "true")
        expect(self.page.locator("#ppanel-workflows")).to_be_visible()
        expect(toggle).to_be_focused()
        self.page.keyboard.press("Enter")
        expect(menu).to_be_visible()
        self.page.keyboard.press("Escape")
        expect(menu).to_be_hidden()
        expect(toggle).to_be_focused()

    def test_more_stays_on_one_line_and_the_menu_stays_on_screen_at_390px(self):
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.open("#/projects/1")
        toggle = self.page.locator("#project-more-toggle")
        expect(toggle).to_be_visible()
        self.assertEqual(toggle.evaluate("(e) => getComputedStyle(e).whiteSpace"), "nowrap")
        self.assertLess(toggle.bounding_box()["height"], 40)
        toggle.click()
        box = self.page.locator("#project-more-menu").bounding_box()
        self.assertGreaterEqual(box["x"], 0)
        self.assertLessEqual(box["x"] + box["width"], 390)

    def reload_project(self):
        # A hash-only navigation keeps the loaded desk, so the changed fixture needs a real reload.
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")

    def test_a_needs_you_row_says_why_it_waits(self):
        # T-16's conversation asked a question: the row shows the question itself.
        self.desk["needs_you"] = [{"kind": "questions", "set_id": "q16", "round": 1, "task_id": 16, "code": "T-16",
                                   "title": "Mission 16", "session_id": "s-b", "created_at": STAMP,
                                   "questions": [{"id": "a", "headline": "Which format should the report use?", "choices": []}]}]
        self.open("#/projects/1")
        row = self.overview().locator('[data-ov-group="needs"] [data-ov-item="task:16"]')
        expect(row).to_have_count(1)
        expect(row.locator(".row-preview")).to_have_text("Which format should the report use?")
        # A conversation that failed says why it stopped.
        self.desk["needs_you"] = [{"kind": "stalled", "session_id": "s-b", "reason": "failed", "title": "Mission 16",
                                   "code": "T-16", "detail": "Permission denied writing report.md", "created_at": STAMP}]
        self.reload_project()
        expect(row.locator(".row-preview")).to_have_text("Couldn\u2019t finish: Permission denied writing report.md")
        # Without a card, the conversation's own asking line is the reason.
        self.desk["needs_you"] = []
        self.reload_project()
        expect(row.locator(".row-preview")).to_have_text("Asked which format")


class ItemConversationTests(WorkbenchHarness):
    """The item conversation: one thread per result, attempts as compact cards, raw detail on demand."""

    FOLDER = "C:\\w"

    def attempt(self, no, status, **extra):
        base = {"id": no, "task_id": 5, "attempt_no": no, "run_id": 100 + no, "status": status,
                "started_at": "2026-12-05T10:0%d:00Z" % no, "ended_at": "2026-12-05T10:0%d:30Z" % no, "result": None, "error": None}
        return {**base, **extra}

    def setUp(self):
        super().setUp()
        self.task = {"id": 5, "code": "T-5", "title": "Launch note", "status": "done", "workspace": self.FOLDER, "ready": False,
                     "waiting_on": [], "parent_id": None, "owner_session": "s-a", "auto": False, "reviewed": False, "criteria": [],
                     "latest_verdict": None, "agent_id": "coder", "agent_name": "Coder", "tool": "copilot", "model": "gpt-5.1",
                     "brief": "RAW PROMPT: write the launch note", "done_when": "A launch note is published", "updated_at": STAMP,
                     "acceptance": {"accepted": False, "accepted_by": None, "accepted_at": None, "accepted_outcome": None, "latest_verdict": None,
                                    "reopened": False, "earlier_accepted_outcome": None, "attempt_count": 3, "history_count": 0, "latest_attempt": None}}
        self.attempts = {"task_id": 5, "attempt_count": 3, "history": [], "latest_attempt": None, "attempts": [
            self.attempt(1, "failed", error="native run 101 ended failed"),
            self.attempt(2, "cancelled"),
            self.attempt(3, "succeeded", result="Launch note drafted and saved.\nSecond line of the long report.")]}
        self.mail = [
            {"id": 1, "at": "2026-12-05T10:00:10Z", "from": "system", "from_session": None, "to_task": 5, "to": "T-5",
             "subject": "Routine result: Weekly note (T-5)", "body": "RAW NOTICE BODY", "workspace": self.FOLDER},
            {"id": 2, "at": "2026-12-05T10:02:10Z", "from": "operator", "from_session": None, "to_task": 5, "to": "T-5",
             "subject": "", "body": "Please keep it short.", "workspace": self.FOLDER}]
        self.desk["tasks"] = [self.task]
        self.desk["agents"].append({"id": "coder", "name": "Coder", "role": "Engineer"})
        self.desk["sessions"].append({"id": "s-a", "agent_id": "coder", "agent_name": "Coder", "state": "stopped", "workspace": self.FOLDER})
        self.desk["needs_you"] = []
        self.desk["grouped_needs"] = []
        self.serve()

    def serve(self):
        self.api_get["/api/tasks/5"] = (200, {"task": self.task, "subtasks": [], "messages": self.mail, "evidence": [{"id": "a1"}]})
        self.api_get["/api/tasks/5/attempts"] = (200, self.attempts)

    def thread(self):
        return self.page.locator("#item-detail [data-item=\"thread\"]")

    def test_attempts_are_compact_cards_with_who_when_outcome_and_evidence(self):
        self.open("#/item/5")
        cards = self.thread().locator("[data-msg-kind=\"attempt\"]")
        expect(cards).to_have_count(3)
        last = self.thread().locator("[data-msg=\"attempt:3\"]")
                # An attempt records no actor of its own, so its card names no one.
        expect(self.thread().locator("[data-msg-kind=\"attempt\"] .who")).to_have_count(0)
        expect(last.locator(".item-msg-head time")).to_have_count(1)
        expect(last.locator("[data-msg-part=\"summary\"]")).to_contain_text("Finished and reported a result.")
        expect(last.locator("[data-msg-part=\"evidence\"]")).to_contain_text("Launch note drafted and saved.")
        expect(last.locator("[data-msg-part=\"item-result\"]")).to_have_count(0)
        expect(self.thread().locator("[data-msg=\"attempt:1\"] [data-msg-part=\"summary\"]")).to_contain_text("Did not finish")
        expect(self.thread().locator("[data-msg=\"attempt:2\"] [data-msg-part=\"summary\"]")).to_contain_text("Stopped before it finished")

    def test_a_reassigned_item_names_the_current_assignee_only_in_the_header(self):
        self.task.update(agent_id="writer", agent_name="Writer", owner_session="s-new")
        self.desk["agents"].append({"id": "writer", "name": "Writer", "role": "Writer"})
        self.desk["sessions"].append({"id": "s-new", "agent_id": "writer", "agent_name": "Writer", "state": "running", "workspace": self.FOLDER})
        self.serve()
        self.open("#/item/5")
        expect(self.page.locator("[data-item=\"who\"]")).to_have_text("Assigned to Writer")
        self.page.locator("[data-item=\"more\"] summary").click()
        expect(self.page.locator("[data-item=\"conversation\"]")).to_have_attribute("href", "#/session/s-new")
        cards = self.thread().locator("[data-msg-kind=\"attempt\"]")
        expect(cards).to_have_count(3)
        self.assertNotIn("Writer", cards.evaluate_all("(els) => els.map((e) => e.textContent).join(' ')").replace("Details", ""))
        expect(cards.locator("a")).to_have_count(0)
        self.assertNotIn("s-new", cards.evaluate_all("(els) => els.map((e) => e.innerHTML).join(' ')"))

    def test_raw_prompt_notices_and_run_text_sit_behind_an_explicit_details_control(self):
        self.open("#/item/5")
        text = self.page.locator("#item-detail").inner_text()
        for raw in ("RAW PROMPT", "RAW NOTICE BODY", "native run 101"):
            self.assertNotIn(raw, text)
        notice = self.thread().locator("[data-msg-kind=\"notice\"]")
        expect(notice).to_contain_text("Routine result: Weekly note")
        self.assertFalse(notice.locator("details").evaluate("(e) => e.open"))
        notice.locator("summary").click()
        expect(notice).to_contain_text("RAW NOTICE BODY")
        failed = self.thread().locator("[data-msg=\"attempt:1\"]")
        failed.locator("summary").click()
        expect(failed).to_contain_text("native run 101 ended failed")
        self.thread().locator("[data-msg=\"attempt:3\"] summary").click()
        expect(self.thread().locator("[data-msg=\"attempt:3\"]")).to_contain_text("Second line of the long report")
        self.page.locator(".item-request summary").click()
        expect(self.page.locator("#item-detail")).to_contain_text("RAW PROMPT: write the launch note")

    def test_the_item_shows_the_result_and_a_way_to_review_it(self):
        self.task["result"] = "Launch note drafted and saved.\nSecond line of the long report."
        self.attempts["attempts"][2]["result"] = None
        self.serve()
        self.open("#/item/5")
        last = self.thread().locator("[data-msg=\"attempt:3\"]")
        # A legacy attempt row recorded no text: the item's result shows as the item's, never as the attempt's report.
        expect(last.locator(".item-msg-summary")).to_have_text("Finished.")
        expect(last.locator("[data-msg-part=\"summary\"]").first).to_be_visible()
        record = last.locator("[data-msg-part=\"item-result\"]")
        expect(record).to_contain_text("Result on record for this item")
        expect(record).to_contain_text("Second line of the long report.")
        expect(last.locator("[data-msg-part=\"evidence\"]")).not_to_contain_text("Launch note drafted")
        expect(self.page.locator("[data-item=\"review\"]")).to_have_attribute("href", re.compile(r"#/inbox\?project=1$"))

    def test_a_finished_attempt_without_a_recorded_result_does_not_claim_one(self):
        self.task["result"] = None
        self.attempts["attempts"][2]["result"] = None
        self.serve()
        self.api_get["/api/tasks/5"] = (200, {"task": self.task, "subtasks": [], "messages": self.mail, "evidence": []})
        self.open("#/item/5")
        last = self.thread().locator("[data-msg=\"attempt:3\"]")
        expect(last.locator("[data-msg-part=\"summary\"]")).to_have_text("Finished.")
        expect(last.locator("[data-msg-part=\"evidence\"]")).to_contain_text("No result recorded for this attempt.")
        self.assertNotIn("reported a result", last.inner_text())

    def test_the_status_badge_follows_the_item_projection(self):
        session = next(s for s in self.desk["sessions"] if s["id"] == "s-a")
        cases = (
            (dict(status="active", result=None), "needs_you", "Needs you"),
            (dict(status="active", result=None), "running", "Working"),
            (dict(status="open", owner_session=None, ready=True, auto=True, result=None), "stopped", "Queued"),
            (dict(status="open", owner_session=None, ready=False, auto=False, result=None), "stopped", "Planned"),
            (dict(status="blocked", owner_session=None, result=None), "stopped", "Blocked"),
            (dict(status="done"), "stopped", "Ready for review"),
        )
        for fields, state, word in cases:
            self.task.update({"owner_session": "s-a", **fields})
            session["state"] = state
            self.serve()
            self.open("#/item/5")
            self.page.reload()
            expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
            expect(self.page.locator("[data-item=\"status\"]")).to_have_text(word)

    def test_the_attempt_card_follows_the_item_without_a_reload(self):
        self.task.update(status="active", result=None)
        self.attempts["attempts"] = [self.attempt(1, "running", ended_at=None)]
        self.serve()
        self.open("#/item/5")
        expect(self.thread().locator("[data-msg=\"attempt:1\"]")).to_contain_text("Working on it.")
        self.task.update(status="done", result="Fresh result text.", updated_at="2026-12-05T10:09:00Z")
        self.attempts["attempts"] = [self.attempt(1, "succeeded", result="Fresh result text.")]
        self.serve()
        expect(self.thread().locator("[data-msg=\"attempt:1\"]")).to_contain_text("Finished and reported a result.", timeout=12000)
        expect(self.thread().locator("[data-msg=\"attempt:1\"]")).to_contain_text("Fresh result text.")

    def test_every_entry_uses_the_same_component_whatever_runs_underneath(self):
        self.open("#/item/5")
        entries = self.thread().locator("article")
        classes = set(entries.evaluate_all("(els) => els.map((e) => e.className)"))
        self.assertEqual(classes, {"feed-item item-msg"})
        # Same structure for an item whose attempts ran elsewhere: only the content differs.
        shape = entries.evaluate_all("(els) => els.map((e) => [...e.children].map((c) => c.className.split(' ')[0]))")
        self.assertTrue(all(row[0] == "item-msg-head" and row[-1] == "item-msg-actions" for row in shape), shape)
        self.assertEqual(self.thread().locator("[data-msg-kind=\"message\"]").count(), 1)
        expect(self.thread().locator("[data-msg-kind=\"message\"]")).to_contain_text("Please keep it short.")
        expect(self.thread().locator("[data-msg-kind=\"message\"] .who")).to_have_text("You")

    def test_many_attempts_stay_one_item_and_the_page_names_no_runtime(self):
        self.open("#/item/5")
        expect(self.page.locator("[data-item=\"attempts\"]")).to_have_text("3 attempts so far. They are all part of this one item.")
        text = self.page.locator("#item-detail").inner_text().lower()
        for name in ("copilot", "gpt-5.1", "opencode", "claude"):
            self.assertNotIn(name, text)
        self.assertEqual(self.page.locator("#item-detail h1").count(), 1)

    def test_accepted_state_comes_only_from_the_server_projection(self):
        # Reviewed and done locally, but the projection says it is not accepted: the page must not say accepted.
        self.task.update(reviewed=True)
        self.serve()
        self.open("#/item/5")
        expect(self.page.locator("[data-item=\"state\"]")).to_be_visible()
        expect(self.page.locator("[data-item=\"accepted\"]")).to_have_count(0)
        self.task["acceptance"].update(accepted=True, accepted_by="Pat", accepted_at=STAMP,
                                       accepted_outcome={"outcome": "Published at /notes/5", "result": "x"})
        self.attempts["history"] = [{"result": "x", "outcome": "Published at /notes/5", "accepted_by": "Pat", "accepted_at": STAMP,
                                     "reopened_at": None, "ended_reason": None, "current": True}]
        self.serve()
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        expect(self.page.locator("[data-item=\"accepted\"]")).to_contain_text("Accepted by Pat")
        expect(self.page.locator("[data-item=\"accepted\"]")).to_contain_text("Published at /notes/5")
        expect(self.thread().locator("[data-msg-kind=\"acceptance\"]")).to_have_count(1)

    def test_a_reopened_item_keeps_the_earlier_outcome_on_record_without_calling_it_accepted(self):
        self.task.update(status="active")
        self.task["acceptance"].update(reopened=True, earlier_accepted_outcome={"outcome": "Published at /notes/5"})
        self.attempts["history"] = [{"result": "x", "outcome": "Published at /notes/5", "accepted_by": "Pat", "accepted_at": STAMP,
                                     "reopened_at": "2026-12-05T10:09:00Z", "ended_reason": "reopened", "current": False}]
        self.serve()
        self.open("#/item/5")
        expect(self.page.locator("[data-item=\"reopened\"]")).to_contain_text("Published at /notes/5")
        expect(self.page.locator("[data-item=\"accepted\"]")).to_have_count(0)
        expect(self.thread().locator("[data-msg-kind=\"acceptance\"]")).to_have_count(2)

    def test_an_overview_row_opens_the_item_conversation_not_the_mission_dialog(self):
        self.api_get["/api/projects/1"] = (200, {"project": {"id": 1, "path": self.FOLDER, "name": "W"}, "missions": [self.task]})
        self.open("#/projects/1")
        self.page.locator("#project-overview [data-ov-item=\"task:5\"] .row-title").click()
        expect(self.page).to_have_url("https://krino.test/#/item/5")
        expect(self.page.locator("#item-detail h1")).to_have_text("Launch note")
        expect(self.page.locator("#dlg-task")).not_to_be_visible()
        expect(self.page.locator("#item-back")).to_have_attribute("href", "#/projects/1")
        # The existing mission dialog is still one click away for managing the item.
        self.page.locator("[data-item=\"more\"] summary").click()
        self.page.locator("[data-item=\"manage\"]").click()
        expect(self.page.locator("#dlg-task")).to_be_visible()

    def cancel_from_item(self):
        self.api_get["/api/projects/1"] = (200, {"project": {"id": 1, "path": self.FOLDER, "name": "W"}, "missions": [self.task]})
        self.open("#/item/5")
        self.page.locator("[data-item=\"more\"] summary").click()
        self.page.locator("[data-item=\"manage\"]").click()
        dialog = self.page.locator("#dlg-task")
        button = dialog.get_by_role("button", name="Cancel mission")
        button.click()
        dialog.get_by_role("button", name="Confirm cancel").click()
        return dialog

    def test_cancel_that_leaves_the_mission_running_is_an_error_not_a_success(self):
        self.task["status"] = "active"
        self.api_post["/api/tasks/5/action"] = {"task": dict(self.task, status="active")}
        self.cancel_from_item()
        expect(self.page.locator("#toasts")).to_contain_text("the mission is still active")
        expect(self.page.locator("#toasts")).not_to_contain_text("cancelled")
        self.assertEqual(self.bodies["/api/tasks/5/action"], {"action": "cancel"})

    def test_cancel_with_no_status_in_the_answer_is_an_error(self):
        self.task["status"] = "active"
        self.api_post["/api/tasks/5/action"] = {}
        self.cancel_from_item()
        expect(self.page.locator("#toasts")).to_contain_text("did not say whether")
        expect(self.page.locator("#toasts")).not_to_contain_text("T-5 cancelled")

    def test_a_pending_confirm_button_survives_a_repaint_and_recovers_after_failure_and_retry(self):
        self.open("#/")
        got = self.page.evaluate("""async () => {
            const m = await import('/ui/modules/core.js');
            let fail; const first = new Promise((_, rej) => { fail = rej; });
            let calls = 0;
            const mk = (run) => { const b = m.confirmBtn({ key: 'test:pending', cls: 'btn', label: 'Cancel', armedLabel: 'Confirm', run }); document.body.append(b); return b; };
            const a = mk(() => { calls++; return first.catch(() => {}); });
            a.click(); a.click();
            const repainted = mk(() => { calls++; });
            const during = { disabled: repainted.disabled, text: repainted.textContent };
            fail(new Error('slow failure'));
            await first.catch(() => {});
            await new Promise((r) => setTimeout(r, 0));
            const after = { disabled: repainted.disabled, text: repainted.textContent, busy: repainted.classList.contains('busy') };
            repainted.click(); repainted.click();
            await new Promise((r) => setTimeout(r, 0));
            return { during, after, calls };
        }""")
        self.assertEqual(got["during"], {"disabled": True, "text": "Working…"})
        self.assertEqual(got["after"], {"disabled": False, "text": "Cancel", "busy": False})
        self.assertEqual(got["calls"], 2)

    def test_cancel_reports_success_only_once_the_mission_is_cancelled(self):
        self.task["status"] = "active"
        self.api_post["/api/tasks/5/action"] = {"task": dict(self.task, status="cancelled")}
        self.cancel_from_item()
        expect(self.page.locator("#toasts")).to_contain_text("T-5 cancelled")

    def test_an_unknown_item_explains_itself(self):
        self.desk["tasks"] = []
        self.api_get["/api/tasks/9"] = (404, {"error": {"code": "NOT_FOUND", "message": "No such mission"}})
        self.api_get["/api/tasks/9/attempts"] = (404, {"error": {"code": "NOT_FOUND", "message": "No such mission"}})
        self.open("#/item/9")
        expect(self.page.locator("#item-detail")).to_contain_text("There is no item here.")


class PromoteTests(WorkbenchHarness):
    """Promoting a project-conversation message to an item, and the item's record of where it came from."""

    def message(self, event_id, text):
        return {"id": event_id, "type": "CUSTOM", "name": "krino.operator_message", "value": {"text": text}, "at": STAMP}

    def reply(self, start_id, text, message_id="m1"):
        return [{"id": start_id, "type": "TEXT_MESSAGE_START", "messageId": message_id, "role": "assistant", "at": STAMP},
                {"id": start_id + 1, "type": "TEXT_MESSAGE_CONTENT", "messageId": message_id, "delta": text, "at": STAMP},
                {"id": start_id + 2, "type": "TEXT_MESSAGE_END", "messageId": message_id, "at": STAMP}]

    def item(self, task_id, workspace, session, message, text="Add dark mode"):
        return {"id": task_id, "code": f"T-{task_id}", "title": "From chat", "status": "open", "workspace": workspace,
                "ready": True, "waiting_on": [], "parent_id": None, "owner_session": None, "auto": True, "reviewed": False,
                "criteria": [], "latest_verdict": None, "brief": text, "updated_at": STAMP,
                "source_session_id": session, "source_message_id": message, "source_message_text": text,
                "acceptance": {"accepted": False, "accepted_by": None, "accepted_at": None, "accepted_outcome": None,
                               "latest_verdict": None, "reopened": False, "earlier_accepted_outcome": None,
                               "attempt_count": 0, "history_count": 0, "latest_attempt": None}}

    def setUp(self):
        super().setUp()
        self.desk["workspaces"] = [{"id": 1, "name": "W", "path": "C:\\w"}, {"id": 2, "name": "V", "path": "C:\\v"}]
        self.desk["tasks"] = []
        self.desk["needs_you"] = []
        self.desk["grouped_needs"] = []
        self.desk["sessions"] += [
            {"id": "chat", "name": "Planning", "origin": "launched", "state": "idle", "status": "idle", "workspace": "C:\\w"},
            {"id": "work", "name": "Worker", "origin": "launched", "state": "idle", "status": "idle", "workspace": "C:\\w", "task_id": 7}]
        self.session_events = {
            "chat": [self.message(11, "Add dark mode"), *self.reply(12, "Try a CSS variable.")],
            "asst": [self.message(31, "Plan the launch")],
            "work": [self.message(41, "Status?")]}

    def url(self, project, message):
        return f"/api/projects/{project}/messages/{message}/promote"

    def draft(self, message):
        """Open the draft dialog for a message; nothing is created until it is saved."""
        self.page.locator(f"[data-promote-btn=\"{message}\"]").click()
        dialog = self.page.locator(f"[data-promote-draft=\"{message}\"]")
        expect(dialog).to_be_visible()
        return dialog

    def make(self, message, start=False, project=None):
        dialog = self.draft(message)
        if project is not None:
            dialog.locator("select").select_option(label=project)
        dialog.locator(f"[data-promote-save=\"{'start' if start else 'planned'}\"]").click()

    def test_a_generated_prompt_is_closed_by_default_and_user_messages_stay_visible(self):
        self.session_events["work"] = [
            {"id": 40, "type": "CUSTOM", "name": "krino.prompt", "at": STAMP,
             "value": {"kind": "start", "text": "Mission T-7: Pick\nProject folder: C:\\w\\private-path"}},
            self.message(41, "Status?")]
        self.open("#/session/work")
        # The original request is not part of the transcript; the title menu opens it.
        expect(self.page.locator("#tl-list .tl-msg.prompt.sys")).to_have_count(0)
        self.assertNotIn("private-path", self.page.locator("#tl-list").inner_text())
        expect(self.page.locator("#tl-list .tl-msg.prompt")).to_contain_text("Status?")
        expect(self.page.locator("#tl-list .tl-msg.prompt").first).to_be_visible()
        self.page.locator("#sv-head summary[aria-label='More actions']").click()
        self.page.locator("#sv-head").get_by_role("button", name="View original request").click()
        expect(self.page.locator("#sv-original")).to_contain_text("Project folder: C:\\w\\private-path")

    def test_make_an_item_opens_an_editable_planned_draft_and_runs_nothing_until_saved(self):
        self.api_post[self.url(1, 11)] = {"task": self.item(20, "C:\\w", "chat", 11), "created": True}
        self.open("#/session/chat")
        dialog = self.draft(11)
        self.assertEqual([p for p in self.posts if "promote" in p[1] or p[1].endswith("/action")], [])
        expect(dialog.locator("input[name=title]")).to_have_value("Add dark mode")
        expect(dialog.locator("textarea[name=brief]")).to_have_value("Add dark mode")
        expect(dialog.locator("[data-promote-source]")).to_contain_text("Add dark mode")
        dialog.locator("input[name=title]").fill("Dark mode, read only")
        dialog.locator("textarea[name=brief]").fill("Investigate only. Do not change files.")
        dialog.locator("[data-promote-save=\"planned\"]").click()
        expect(self.page.locator("[data-promote=\"11\"]")).to_contain_text("Made item T-20")
        self.assertEqual(self.bodies[self.url(1, 11)], {"title": "Dark mode, read only", "brief": "Investigate only. Do not change files.", "auto": False})
        self.assertNotIn(("POST", "/api/tasks/20/action"), self.posts)

    def test_save_and_start_is_the_explicit_start(self):
        self.api_post[self.url(1, 11)] = {"task": self.item(20, "C:\\w", "chat", 11), "created": True}
        self.api_post["/api/tasks/20/action"] = {"task": self.item(20, "C:\\w", "chat", 11)}
        self.open("#/session/chat")
        self.make(11, start=True)
        expect(self.page.locator("[data-promote=\"11\"]")).to_contain_text("Made item T-20")
        self.assertEqual(self.bodies["/api/tasks/20/action"], {"action": "start"})

    def test_a_failed_start_keeps_the_planned_item_and_never_claims_it_started(self):
        self.api_post[self.url(1, 11)] = {"task": self.item(20, "C:\\w", "chat", 11), "created": True}
        self.api_errors["/api/tasks/20/action"] = (409, "TASK_CLOSED", "Cannot start")
        self.open("#/session/chat")
        self.make(11, start=True)
        expect(self.page.locator("#toasts")).to_contain_text("Cannot start")
        expect(self.page.locator("#toasts")).to_contain_text("saved as planned")
        expect(self.page.locator("#toasts")).not_to_contain_text("Item started")
        expect(self.page.locator("[data-promote=\"11\"]")).to_contain_text("Made item T-20")

    def test_save_and_start_on_an_existing_item_starts_nothing(self):
        self.api_post[self.url(1, 11)] = {"task": self.item(20, "C:\\w", "chat", 11), "created": False}
        self.open("#/session/chat")
        self.make(11, start=True)
        expect(self.page.locator("#toasts")).to_contain_text("nothing was started")
        expect(self.page.locator("#toasts")).not_to_contain_text("Item started")
        self.assertNotIn(("POST", "/api/tasks/20/action"), self.posts)

    def test_a_failed_save_keeps_the_draft_as_typed(self):
        self.api_errors[self.url(1, 11)] = (500, "boom", "Could not save")
        self.open("#/session/chat")
        dialog = self.draft(11)
        dialog.locator("input[name=title]").fill("My own title")
        dialog.locator("[data-promote-save=\"planned\"]").click()
        expect(self.page.locator("#toasts")).to_contain_text("Could not save")
        expect(dialog).to_be_visible()
        expect(dialog.locator("input[name=title]")).to_have_value("My own title")
        expect(dialog.locator("[data-promote-save=\"planned\"]")).to_be_enabled()
        expect(dialog.locator("[data-promote-save=\"start\"]")).to_be_enabled()

    def test_an_unconfirmed_remote_stop_is_shown_on_the_session_with_a_retry(self):
        next(x for x in self.desk["sessions"] if x["id"] == "chat")["remote_stop"] = "remote unreachable"
        self.open("#/session/chat")
        note = self.page.locator("[data-remote-stop]")
        expect(note).to_contain_text("has not confirmed")
        expect(note.get_by_role("button", name="Retry stop")).to_be_visible()

    def test_a_single_project_is_still_an_explicit_choice(self):
        self.desk["workspaces"] = [{"id": 1, "name": "W", "path": "C:\\w"}]
        self.open("#/assistant")
        dialog = self.draft(31)
        expect(dialog.locator("select")).to_have_value("")
        dialog.locator("[data-promote-save=\"planned\"]").click()
        expect(dialog.locator("[data-promote-error]")).to_contain_text("Choose the project")
        self.assertEqual([p for p in self.posts if "promote" in p[1]], [])

    def test_promoting_a_message_makes_an_item_in_its_project_and_links_it(self):
        self.api_post[self.url(1, 11)] = {"task": self.item(21, "C:\\w", "chat", 11), "created": True}
        self.open("#/session/chat")
        expect(self.page.locator("[data-promote-btn]")).to_have_count(2)
        self.make(11)
        done = self.page.locator("[data-promote=\"11\"]")
        expect(done).to_contain_text("Made item T-21 in W")
        self.assertIn(("POST", self.url(1, 11)), self.posts)
        expect(done.locator("a")).to_have_attribute("href", "#/item/21")
        # A streamed reply is promoted by its start event, not a content event.
        self.api_post[self.url(1, 12)] = {"task": self.item(22, "C:\\w", "chat", 12, "Try a CSS variable."), "created": True}
        self.make(12)
        expect(self.page.locator("[data-promote=\"12\"]")).to_contain_text("Made item T-22")

    def test_the_assistant_names_the_project_the_item_goes_to(self):
        self.api_post[self.url(2, 31)] = {"task": self.item(23, "C:\\v", "asst", 31, "Plan the launch"), "created": True}
        self.open("#/assistant")
        # No project is chosen for the person: saving without a choice is refused.
        dialog = self.draft(31)
        expect(dialog.locator("select")).to_have_value("")
        dialog.locator("[data-promote-save=\"planned\"]").click()
        expect(dialog.locator("[data-promote-error]")).to_contain_text("Choose the project")
        self.assertEqual([p for p in self.posts if "promote" in p[1]], [])
        dialog.locator("select").select_option(label="V")
        dialog.locator("[data-promote-save=\"planned\"]").click()
        expect(self.page.locator("[data-promote=\"31\"]")).to_contain_text("Made item T-23 in V")
        self.assertIn(("POST", self.url(2, 31)), self.posts)

    def test_re_promoting_returns_the_existing_item_and_opens_it_in_its_own_project(self):
        existing = self.item(24, "C:\\v", "chat", 11)
        self.api_post[self.url(1, 11)] = {"task": existing, "created": False}
        self.api_get["/api/tasks/24"] = (200, {"task": existing, "subtasks": [], "messages": [], "evidence": []})
        self.api_get["/api/tasks/24/attempts"] = (200, {"task_id": 24, "attempt_count": 0, "history": [], "latest_attempt": None, "attempts": []})
        self.open("#/session/chat")
        self.page.locator("#project-filter").select_option("C:\\w")
        self.make(11)
        done = self.page.locator("[data-promote=\"11\"]")
        expect(done).to_contain_text("Already an item: T-24 in V")
        self.assertNotIn("Made item", done.inner_text())
        done.locator("a").click()
        expect(self.page).to_have_url("https://krino.test/#/item/24")
        expect(self.page.locator("#project-filter")).to_have_value("C:\\v")
        expect(self.page.locator("[data-item=\"title\"]")).to_have_text("From chat")

    def test_an_item_already_made_from_a_message_shows_instead_of_the_button(self):
        self.desk["tasks"] = [self.item(25, "C:\\w", "chat", 11),
                              self.item(26, "C:\\w", "other-chat", 12, "Elsewhere")]
        self.open("#/session/chat")
        expect(self.page.locator("[data-promote=\"11\"]")).to_contain_text("Already an item: T-25")
        # Another conversation's message with the same number is not this message.
        expect(self.page.locator("[data-promote=\"12\"]")).not_to_contain_text("T-26")
        expect(self.page.locator("[data-promote-btn=\"12\"]")).to_have_count(1)

    def test_a_pruned_source_shows_the_saved_text_and_links_to_no_turn(self):
        gone = self.item(27, "C:\\w", "deleted-session", 5, "Plan the launch\nwith the new pricing")
        self.desk["tasks"] = [gone]
        self.api_get["/api/tasks/27"] = (200, {"task": gone, "subtasks": [], "messages": [], "evidence": []})
        self.api_get["/api/tasks/27/attempts"] = (200, {"task_id": 27, "attempt_count": 0, "history": [], "latest_attempt": None, "attempts": []})
        self.open("#/item/27")
        source = self.page.locator("[data-item=\"source\"]")
        expect(source).to_contain_text("Started from a conversation message")
        expect(source.locator("[data-item=\"source-text\"]")).to_contain_text("with the new pricing")
        expect(source.locator("[data-item=\"source-gone\"]")).to_be_visible()
        expect(source.locator("a")).to_have_count(0)

    def test_the_source_links_to_the_conversation_only_when_it_exists_and_never_to_a_turn(self):
        live = self.item(28, "C:\\w", "chat", 11)
        self.desk["tasks"] = [live]
        self.api_get["/api/tasks/28"] = (200, {"task": live, "subtasks": [], "messages": [], "evidence": []})
        self.api_get["/api/tasks/28/attempts"] = (200, {"task_id": 28, "attempt_count": 0, "history": [], "latest_attempt": None, "attempts": []})
        self.open("#/item/28")
        link = self.page.locator("[data-item=\"source-conversation\"]")
        expect(link).to_have_attribute("href", "#/session/chat")
        self.assertNotIn("11", link.get_attribute("href"))
        expect(self.page.locator("[data-item=\"source-text\"]")).to_contain_text("Add dark mode")

    def test_no_control_without_a_message_id_and_none_on_a_work_session(self):
        self.session_events["chat"] = [{"id": 50, "type": "TEXT_MESSAGE_CONTENT", "messageId": "orphan", "delta": "no start", "at": STAMP}]
        self.open("#/session/chat")
        expect(self.page.locator(".tl-msg")).to_have_count(1)
        expect(self.page.locator("[data-promote] > *")).to_have_count(0)
        self.open("#/session/work")
        expect(self.page.locator(".tl-msg")).to_have_count(1)
        expect(self.page.locator("[data-promote] > *")).to_have_count(0)

    def test_a_refused_promotion_says_why_and_claims_no_item(self):
        self.api_errors[self.url(1, 11)] = (409, "NOT_A_CONVERSATION", "Only messages in the project conversation can be promoted")
        self.open("#/session/chat")
        self.make(11)
        expect(self.page.locator("#toasts")).to_contain_text("Only messages in the project conversation")
        expect(self.page.locator("[data-promote=\"11\"] [data-promote-state]")).to_have_count(0)
        expect(self.page.locator("[data-promote-btn=\"11\"]")).to_be_enabled()

    def logical_projects(self, name="Launch plan", with_workspace=True):
        """One ordinary project and one folderless logical project, whose private workspace carries an old name."""
        self.desk["workspaces"] = [{"id": 1, "name": "W", "path": "C:\\w"},
                                   {"id": 3, "name": "Old private name", "path": "C:\\m\\private", "managed": True}]
        logical_links = [{"id": "k2", "kind": "workspace", "workspace_id": 3, "target": None, "path": "C:\\m\\private"}] if with_workspace else []
        self.api_get["/api/project-identities"] = (200, {"projects": [
            {"id": "P1", "name": "W", "links": [{"id": "k1", "kind": "workspace", "workspace_id": 1, "target": None, "path": "C:\\w"}]},
            {"id": "L1", "name": name, "links": logical_links}]})

    def picker(self):
        return self.page.locator("[data-promote-draft=\"31\"] select")

    def test_the_assistant_lists_projects_by_name_and_never_the_private_workspace(self):
        self.logical_projects(name="Launch plan renamed")
        self.open("#/assistant")
        self.draft(31)
        expect(self.picker().locator("option")).to_have_count(3)
        self.assertEqual(self.picker().locator("option").all_inner_texts(), ["Choose a project…", "W", "Launch plan renamed"])
        self.assertNotIn("Old private name", self.page.locator("[data-promote-draft=\"31\"]").inner_text())

    def test_promoting_into_a_logical_project_goes_to_its_workspace_and_names_the_project(self):
        self.logical_projects(name="Launch plan renamed")
        self.api_post[self.url(3, 31)] = {"task": self.item(30, "C:\\m\\private", "asst", 31, "Plan the launch"), "created": True}
        self.open("#/assistant")
        self.make(31, project="Launch plan renamed")
        done = self.page.locator("[data-promote=\"31\"]")
        expect(done).to_contain_text("Made item T-30 in Launch plan renamed")
        self.assertNotIn("Old private name", done.inner_text())
        self.assertIn(("POST", self.url(3, 31)), self.posts)
        self.assertNotIn(("POST", "/api/project-identities/L1/workspace"), self.posts)

    def test_a_folderless_project_gets_its_private_workspace_once_and_re_promote_makes_no_second(self):
        self.logical_projects(with_workspace=False)
        self.api_post["/api/project-identities/L1/workspace"] = {"workspace_id": 3, "project": {"id": "L1"}}
        self.on_post["/api/project-identities/L1/workspace"] = self.logical_projects
        existing = self.item(31, "C:\\m\\private", "asst", 31, "Plan the launch")
        self.api_post[self.url(3, 31)] = {"task": existing, "created": False}
        self.open("#/assistant")
        self.make(31, project="Launch plan")
        done = self.page.locator("[data-promote=\"31\"]")
        expect(done).to_contain_text("Already an item: T-31 in Launch plan")
        self.assertNotIn("Made item", done.inner_text())
        self.assertEqual(self.posts.count(("POST", "/api/project-identities/L1/workspace")), 1)
        self.assertEqual(self.posts.count(("POST", self.url(3, 31))), 1)
        # Once the project has its workspace link, promoting from the same picker never asks for another.
        self.logical_projects()
        self.desk["tasks"] = []
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        self.make(31, project="Launch plan")
        expect(self.page.locator("[data-promote=\"31\"]")).to_contain_text("Already an item")
        self.assertEqual(self.posts.count(("POST", "/api/project-identities/L1/workspace")), 1)

    def test_a_freeform_session_in_a_logical_project_promotes_into_it(self):
        self.logical_projects(name="Launch plan renamed")
        self.desk["sessions"].append({"id": "lp", "name": "Launch chat", "origin": "launched", "state": "idle", "status": "idle",
                                      "workspace": "C:\\m\\private"})
        self.session_events["lp"] = [self.message(61, "Draft the announcement")]
        self.api_post[self.url(3, 61)] = {"task": self.item(32, "C:\\m\\private", "lp", 61, "Draft the announcement"), "created": True}
        self.open("#/session/lp")
        self.make(61)
        expect(self.page.locator("[data-promote=\"61\"]")).to_contain_text("Made item T-32 in Launch plan renamed")
        self.assertIn(("POST", self.url(3, 61)), self.posts)

    def test_a_freeform_session_with_no_project_shows_a_disabled_button_that_says_why(self):
        self.desk["sessions"].append({"id": "lost", "name": "Loose chat", "origin": "launched", "state": "idle", "status": "idle",
                                      "workspace": "C:\\nowhere"})
        self.session_events["lost"] = [self.message(71, "Where does this go?")]
        self.open("#/session/lost")
        button = self.page.locator("[data-promote-btn=\"71\"]")
        expect(button).to_be_disabled()
        expect(self.page.locator("[data-promote=\"71\"] [data-promote-why]")).to_contain_text("nowhere to put an item")
        button.click(force=True)
        self.assertEqual([p for p in self.posts if "promote" in p[1]], [])
        # An ineligible session (it works a mission) shows no control at all.
        self.open("#/session/work")
        expect(self.page.locator("[data-promote] > *")).to_have_count(0)


class AcceptedAndReopenedUiTests(WorkbenchHarness):
    """#91 part 2: accepted and reopened show wherever the item shows, from the server projection only.

    The fixture plays the server: accept and reopen change the task and its projection together, the UI
    never decides either.
    """

    FOLDER = "C:\\w"
    LATER = "2026-12-05T10:09:00Z"

    def setUp(self):
        super().setUp()
        self.history = []
        self.task = {"id": 5, "code": "T-5", "title": "Launch note", "status": "active", "workspace": self.FOLDER, "ready": False,
                     "waiting_on": [], "parent_id": None, "owner_session": None, "auto": False, "reviewed": False, "criteria": [],
                     "latest_verdict": None, "agent_id": "coder", "agent_name": "Coder", "tool": "copilot", "model": "gpt-5.1",
                     "brief": "Write the launch note", "done_when": "A launch note is published", "updated_at": STAMP, "result": None,
                     "acceptance": {"accepted": False, "accepted_by": None, "accepted_at": None, "accepted_outcome": None, "latest_verdict": None,
                                    "reopened": False, "earlier_accepted_outcome": None, "attempt_count": 1, "history_count": 0, "latest_attempt": None}}
        self.desk["tasks"] = [self.task]
        self.desk["agents"].append({"id": "coder", "name": "Coder", "role": "Engineer"})
        self.desk["needs_you"] = []
        self.desk["grouped_needs"] = []
        self.serve()

    def serve(self):
        self.api_get["/api/tasks/5"] = (200, {"task": self.task, "subtasks": [], "messages": [], "evidence": []})
        self.api_get["/api/tasks/5/attempts"] = (200, {"task_id": 5, "attempt_count": 1, "attempts": [], "latest_attempt": None,
                                                        "history": [dict(h) for h in self.history]})
        self.api_get["/api/projects/1"] = (200, {"project": {"id": 1, "path": self.FOLDER, "name": "W"}, "missions": [self.task]})

    def route(self, route):
        request = route.request
        if request.method == "POST" and unquote(urlsplit(request.url).path) == "/api/tasks/5/action" \
                and (request.post_data_json or {}).get("action") == "reopen":
            self.server_reopen()
        super().route(route)

    def server_accept(self, outcome, by="Pat", legacy=False):
        entry = {"result": outcome, "outcome": outcome, "accepted_by": None if legacy else by, "accepted_at": None if legacy else STAMP,
                 "reopened_at": None, "ended_reason": None, "legacy": legacy, "current": True}
        if not legacy:
            self.history.append(entry)
        self.task.update(status="done", reviewed=True, result=outcome)
        self.task["acceptance"].update(accepted=True, accepted_by=entry["accepted_by"], accepted_at=entry["accepted_at"], accepted_outcome=entry,
                                       reopened=False, earlier_accepted_outcome=None, history_count=len(self.history))
        self.serve()

    def server_reopen(self):
        entry = self.history[-1] if self.history else {"result": self.task["result"], "outcome": self.task["result"], "accepted_by": None,
                                                         "accepted_at": None, "legacy": True}
        entry.update(reopened_at=self.LATER, ended_reason="reopened", current=False)
        if entry not in self.history:
            self.history.append(entry)
        self.task.update(status="open", reviewed=False, ready=True, owner_session=None)
        self.task["acceptance"].update(accepted=False, accepted_by=None, accepted_at=None, accepted_outcome=None, reopened=True,
                                       earlier_accepted_outcome=dict(entry), history_count=len(self.history))
        self.serve()

    def surfaces(self, accepted_text=None, reopened_text=None):
        """Every place the item shows: board, project overview, item page, mission dialog."""
        page = self.page
        accepted = '[data-acceptance="accepted"], [data-item="accepted"], [data-ov="accepted"]'
        self.open("#/missions")
        expect(page.locator("#work-board")).to_contain_text("Launch note")
        board = page.locator("#work-board")
        expect(board.locator('[data-acceptance="accepted"]')).to_have_count(1 if accepted_text else 0)
        expect(board.locator('[data-acceptance="reopened"]')).to_have_count(1 if reopened_text else 0)
        self.open("#/projects/1")
        row = page.locator('#project-overview [data-ov-item="task:5"]')
        expect(row).to_have_count(1)
        # A row is one line now; an accepted row is listed under Accepted, and its outcome is read on the item.
        expect(page.locator('#project-overview [data-ov-group="accepted"] [data-ov-item="task:5"]')).to_have_count(1 if accepted_text else 0)
        self.open("#/item/5")
        expect(page.locator("#item-detail h1")).to_have_text("Launch note")
        expect(page.locator('[data-item="accepted"]')).to_have_count(1 if accepted_text else 0)
        expect(page.locator('[data-item="reopened"]')).to_have_count(1 if reopened_text else 0)
        page.locator('[data-item="more"] summary').click()
        page.locator('[data-item="manage"]').click()
        dialog = page.locator("#dlg-task")
        expect(dialog).to_be_visible()
        expect(dialog.locator('[data-acceptance="accepted"]')).to_have_count(1 if accepted_text else 0)
        expect(dialog.locator('[data-acceptance="reopened"]')).to_have_count(1 if reopened_text else 0)
        if accepted_text:
            for node in [page.locator('[data-item="accepted"]'), dialog.locator('[data-acceptance="accepted"]')]:
                expect(node).to_contain_text(accepted_text)
        if reopened_text:
            expect(page.locator('[data-item="reopened"]')).to_contain_text(reopened_text)
            expect(dialog.locator('[data-acceptance="reopened"]')).to_contain_text(reopened_text)
        # The word Accepted never survives anywhere once it is not accepted.
        if not accepted_text:
            expect(page.locator(accepted)).to_have_count(0)

    def test_accepted_shows_everywhere_with_its_outcome(self):
        self.server_accept("Published at /notes/5")
        self.surfaces(accepted_text="Published at /notes/5")

    def test_reopen_is_deliberate_and_clears_accepted_everywhere(self):
        self.server_accept("Published at /notes/5")
        self.open("#/item/5")
        control = self.page.locator('[data-item="reopen"] [data-act="reopen"]')
        expect(control).to_have_text("Reopen…")
        control.click()
        start = self.page.locator('[data-item="reopen"] [data-act="reopen-start"]')
        expect(start).to_have_text("Reopen and start")
        expect(self.page.locator('[data-item="reopen"] [data-reopen="text"]')).to_be_visible()
        self.assertNotIn(("POST", "/api/tasks/5/action"), self.posts, "the first click only opens the step")
        start.click()
        expect(self.page.locator('[data-item="reopened"]')).to_contain_text("Published at /notes/5")
        self.assertEqual(self.bodies["/api/tasks/5/action"], {"action": "reopen"}, "no text: the body stays as before")
        expect(self.page.locator('[data-item="accepted"]')).to_have_count(0)
        self.surfaces(reopened_text="Published at /notes/5")
        # The earlier acceptance stays in the conversation as history, not as a current label.
        self.page.locator("#item-detail").get_by_text("This outcome stays on record.").first.wait_for()

    def test_reopen_sends_what_needs_to_change_and_cancel_sends_nothing(self):
        self.server_accept("Published at /notes/5")
        self.open("#/item/5")
        self.page.locator('[data-item="reopen"] [data-act="reopen"]').click()
        field = self.page.locator('[data-item="reopen"] [data-reopen="text"]')
        field.fill("Cover the empty-input case")
        self.page.locator('[data-item="reopen"] [data-act="reopen-cancel"]').click()
        expect(self.page.locator('[data-item="reopen"] [data-reopen="panel"]')).to_be_hidden()
        self.assertNotIn(("POST", "/api/tasks/5/action"), self.posts)
        self.page.locator('[data-item="reopen"] [data-act="reopen"]').click()
        expect(field).to_have_value("")
        field.fill("  Cover the empty-input case\nand retries  ")
        self.page.locator('[data-item="reopen"] [data-act="reopen-start"]').click()
        expect(self.page.locator('[data-item="reopened"]')).to_contain_text("Published at /notes/5")
        self.assertEqual(self.bodies["/api/tasks/5/action"],
                         {"action": "reopen", "text": "Cover the empty-input case\nand retries"})

    def test_accepting_again_shows_the_new_outcome_and_keeps_the_old_one_on_record(self):
        self.server_accept("Version one")
        self.server_reopen()
        self.server_accept("Version two", by="Ada")
        self.surfaces(accepted_text="Version two")
        self.assertNotIn("Version one", self.page.locator('[data-item="accepted"]').inner_text())
        self.open("#/item/5")
        # Both acceptances and the reopen between them are in the conversation.
        expect(self.page.locator('[data-item="thread"] [data-msg-kind="acceptance"]')).to_have_count(3)

    def test_a_legacy_accepted_task_with_no_acceptance_row_invents_no_who_or_when(self):
        self.server_accept("Old accepted result", legacy=True)
        self.surfaces(accepted_text="Old accepted result")
        self.open("#/item/5")
        self.page.keyboard.press("Escape")
        expect(self.page.locator("#dlg-task")).not_to_be_visible()
        text = self.page.locator('[data-item="accepted"]').inner_text()
        self.assertNotIn(" by ", text)
        self.assertEqual(self.page.locator('[data-item="thread"] [data-msg-kind="acceptance"]').count(), 0)
        self.page.locator('[data-item="reopen"] [data-act="reopen"]').click()
        self.page.locator('[data-item="reopen"] [data-act="reopen-start"]').click()
        expect(self.page.locator('[data-item="reopened"]')).to_contain_text("Old accepted result")

    def test_the_item_page_renders_no_stray_null_text(self):
        for state in ("open", "accepted", "reopened"):
            self.history = []
            self.task["acceptance"].update(accepted=False, reopened=False, accepted_outcome=None, earlier_accepted_outcome=None)
            self.task.update(status="active", reviewed=False)
            if state == "accepted":
                self.server_accept("Published")
            elif state == "reopened":
                self.server_accept("Published")
                self.server_reopen()
            self.serve()
            self.open("#/item/5")
            expect(self.page.locator("#item-detail h1")).to_have_text("Launch note")
            self.assertNotRegex(self.page.locator("#item-detail").inner_text(), r"(^|\s)null(\s|$)", state)
            self.page.reload()

    def test_a_done_task_the_server_does_not_call_accepted_is_never_labelled_accepted(self):
        self.task.update(status="done", reviewed=True, result="Finished by the agent")
        self.serve()
        self.surfaces()
        self.open("#/missions")
        expect(self.page.locator("#work-board")).to_contain_text("Finished, not accepted yet")


class TrackerWritebackUiTests(AcceptedAndReopenedUiTests):
    """#94 UI slice: the three writeback labels, the Inbox retry and the conflict details.

    The fixture plays the server: it returns the tracker projection `tracker.writeback` that #105 defines
    (state, label, conflict) and a `tracker_failed` card; the UI only shows them and asks for a retry.
    """

    # Reuse the #91 fixture without running its tests a second time.
    for _name in [n for n in dir(AcceptedAndReopenedUiTests) if n.startswith("test_")]:
        locals()[_name] = None
    del _name

    WORDS = {"saved": "Accepted · saved to GitHub",
             "pending": "Accepted · GitHub update pending (retrying)",
             "failed": "Accepted · GitHub update failed. Needs you."}

    def tracker(self, state, conflict=False):
        error = "The Result field was edited on GitHub; it was not overwritten. Restore or clear it there, then retry" if conflict else \
            ("GitHub is unavailable" if state == "failed" else None)
        self.api_get["/api/tasks/5/tracker"] = (200, {"tracker": {
            "linked": True, "connection_id": "c1", "item_id": "PVTI_1", "result_field": {"field_id": "F1", "name": "Result"},
            "writeback": {"acceptance_id": 1, "state": state, "label": self.WORDS[state], "attempts": 1, "last_error": error,
                          "conflict": conflict, "value": "Published at /notes/5"}}})

    def failed_card(self, conflict=False):
        card = {"kind": "tracker_failed", "task_id": 5, "code": "T-5", "title": "Launch note", "workspace_id": 1, "acceptance_id": 1,
                "item_id": "PVTI_1", "attempts": 5, "label": self.WORDS["failed"], "suggested_actions": ["retry"],
                "detail": "The Result field was edited on GitHub; it was not overwritten. Restore or clear it there, then retry" if conflict else "GitHub is unavailable",
                "conflict": conflict, "field_name": "Result", "result": "Published at /notes/5"}
        self.desk["needs_you"] = [card]
        self.desk["grouped_needs"] = [{"group_id": "task:5", "kind": "mission", "task_id": 5, "code": "T-5", "title": "Launch note",
                                       "session_ids": [], "items": [card], "checklist": []}]

    def test_the_item_shows_each_of_the_three_labels_in_words(self):
        self.server_accept("Published at /notes/5")
        for i, (state, word) in enumerate(self.WORDS.items()):
            self.tracker(state)
            if i:
                self.page.reload()
            else:
                self.open("#/item/5")
            line = self.page.locator('[data-item="writeback"]')
            expect(line).to_have_text(word)
            expect(line).to_have_attribute("data-writeback", state)
            expect(self.page.locator('[data-item="writeback-retry"]')).to_have_count(1 if state == "failed" else 0)
            if state == "failed":
                expect(self.page.locator('[data-item="writeback-retry"]')).to_have_text("Retry GitHub update")

    def test_no_label_without_a_link_or_an_acceptance(self):
        self.server_accept("Published at /notes/5")
        self.open("#/item/5")
        expect(self.page.locator('[data-item="accepted"]')).to_have_count(1)
        expect(self.page.locator('[data-item="writeback"]')).to_have_count(0)
        self.server_reopen()
        self.tracker("saved")
        self.page.reload()
        expect(self.page.locator('[data-item="reopened"]')).to_have_count(1)
        expect(self.page.locator('[data-item="writeback"]')).to_have_count(0)

    def test_the_inbox_card_retries_the_update_without_rerunning_the_work(self):
        self.server_accept("Published at /notes/5")
        self.failed_card()

        def retried():
            self.desk["needs_you"] = []
            self.desk["grouped_needs"] = []
        self.on_post["/api/tasks/5/tracker/retry"] = retried
        self.open("#/inbox")
        card = self.page.locator(".need-tracker-failed")
        expect(card).to_have_count(1)
        expect(card).to_contain_text("T-5")
        expect(card).to_contain_text(self.WORDS["failed"])
        expect(card).to_contain_text("GitHub is unavailable")
        expect(card).to_contain_text("The work is not run again")
        card.locator('[data-tracker="retry"]').click()
        self.page.wait_for_function("() => !document.querySelector('.need-tracker-failed')")
        self.assertIn(("POST", "/api/tasks/5/tracker/retry"), self.posts)
        self.assertEqual([p for m, p in self.posts if "/action" in p or "/run" in p], [], "the work is not rerun")
        self.assertNotIn(("POST", "/api/tasks/5/action"), self.posts)

    def test_a_retry_that_comes_back_failed_keeps_the_card_actionable(self):
        self.server_accept("Published at /notes/5")
        self.failed_card(conflict=True)
        failed = {"tracker": {"linked": True, "writeback": {"state": "failed", "label": self.WORDS["failed"], "conflict": True}}}
        self.api_post["/api/tasks/5/tracker/retry"] = failed
        self.open("#/inbox")
        card = self.page.locator(".need-tracker-failed")
        retry = card.locator('[data-tracker="retry"]')
        retry.click()
        self.page.wait_for_function("() => document.querySelectorAll('[data-tracker=retry]').length === 1")
        self.page.wait_for_timeout(300)
        expect(card).to_have_count(1)
        expect(retry).to_be_enabled()
        self.assertEqual(len([1 for m, p in self.posts if p == "/api/tasks/5/tracker/retry"]), 1)
        # Resolved on GitHub: the second retry succeeds and the card clears. The work is never rerun.
        self.api_post["/api/tasks/5/tracker/retry"] = {"tracker": {"linked": True, "writeback": {"state": "pending"}}}

        def resolved():
            self.desk["needs_you"] = []
            self.desk["grouped_needs"] = []
        self.on_post["/api/tasks/5/tracker/retry"] = resolved
        retry.click()
        self.page.wait_for_function("() => !document.querySelector('.need-tracker-failed')")
        self.assertEqual(len([1 for m, p in self.posts if p == "/api/tasks/5/tracker/retry"]), 2)
        self.assertNotIn(("POST", "/api/tasks/5/action"), self.posts)

    def test_conflict_instructions_and_a_clipped_result_is_a_preview(self):
        self.server_accept("Published at /notes/5")
        self.failed_card(conflict=True)
        self.desk["needs_you"][0]["result_clipped"] = True
        self.open("#/inbox")
        conflict = self.page.locator('.need-tracker-failed [data-tracker="conflict"]')
        expect(conflict).to_contain_text("accepted result (preview)")
        expect(conflict).to_contain_text("before Krino’s first attempt (clear it only if it was empty)")
        expect(conflict).to_contain_text("set it to exactly the accepted result")
        expect(self.page.locator('.need-tracker-failed [data-tracker="retry"]')).to_be_visible()

    def test_a_field_conflict_says_which_field_and_what_differs(self):
        self.server_accept("Published at /notes/5")
        self.failed_card(conflict=True)
        self.open("#/inbox")
        conflict = self.page.locator('.need-tracker-failed [data-tracker="conflict"]')
        expect(conflict.locator('[data-tracker="conflict-field"]')).to_have_text("“Result”")
        expect(conflict.locator('[data-tracker="conflict-ours"]')).to_have_text("Published at /notes/5")
        expect(conflict).to_contain_text("On GitHub: a different value.")
        expect(conflict).to_contain_text("did not overwrite it")
        expect(self.page.locator('.need-tracker-failed [data-tracker="detail"]')).to_have_count(0)
        # The same details sit on the item page.
        self.tracker("failed", conflict=True)
        self.open("#/item/5")
        expect(self.page.locator('[data-item="state"] [data-tracker="conflict-field"]')).to_have_text("“Result”")
        expect(self.page.locator('[data-item="state"] [data-tracker="conflict-ours"]')).to_have_text("Published at /notes/5")



class LogicalProjectSeamTests(WorkbenchHarness):
    """#84/#86 for #92: create, open and rename a folderless project from the UI, over the one identity API."""

    FOLDER = "C:\\m\\p9"

    def setUp(self):
        super().setUp()
        self.desk["tasks"] = []
        self.desk["needs_you"] = []
        self.desk["grouped_needs"] = []
        self.desk["workspaces"] = [{"id": 1, "name": "W", "path": "C:\\w"}]
        self.session_events = {"asst": [{"id": 31, "type": "CUSTOM", "name": "krino.operator_message",
                                         "value": {"text": "Plan the launch"}, "at": STAMP}]}
        self.logical = None  # the one logical project the fake server holds: {"name", "workspace": bool}
        self.serve()
        self.on_post["/api/project-identities"] = self.server_create
        self.on_post["/api/project-identities/L9/workspace"] = self.server_workspace
        self.on_post["/api/project-identities/L9"] = self.server_rename

    def serve(self):
        """The fake server's answers, rebuilt from its state after every write."""
        identities = [{"id": "P1", "name": "W", "links": [{"id": "k1", "kind": "workspace", "workspace_id": 1, "path": "C:\\w"}]}]
        projects = [{"id": 1, "name": "W", "path": "C:\\w", "missions_open": 0, "working": 0, "managed": False}]
        self.desk["workspaces"] = [w for w in self.desk["workspaces"] if not w.get("managed")]
        if self.logical:
            links = [{"id": "k9", "kind": "workspace", "workspace_id": 9, "path": self.FOLDER}] if self.logical["workspace"] else []
            identities.append({"id": "L9", "name": self.logical["name"], "objective": self.logical.get("objective", ""), "links": links})
            if self.logical["workspace"]:
                row = {"id": 9, "name": self.logical["name"], "path": self.FOLDER, "managed": True}
                self.desk["workspaces"].append(row)
                projects.append({**row, "missions_open": 0, "working": 0})
                self.api_get["/api/projects/9"] = (200, {"project": {**row, "missions_open": 0, "working": 0}, "missions": []})
        self.api_get["/api/project-identities"] = (200, {"projects": identities})
        self.api_get["/api/projects"] = (200, {"projects": projects})
        self.api_post["/api/project-identities"] = {"project": {"id": "L9", "name": (self.logical or {}).get("name", ""), "links": []}}
        self.api_post["/api/project-identities/L9/workspace"] = {"workspace_id": 9, "project": {"id": "L9"}}
        self.api_post["/api/project-identities/L9"] = {"project": {"id": "L9", "name": (self.logical or {}).get("name", "")}}

    def server_create(self):
        body = self.bodies["/api/project-identities"]
        self.logical = {"name": body["name"], "objective": body.get("objective", ""), "workspace": False}
        self.serve()

    def server_workspace(self):
        self.logical["workspace"] = True
        self.serve()

    def server_rename(self):
        body = self.bodies["/api/project-identities/L9"]
        self.logical["name"] = body["name"]
        if "objective" in body:
            self.logical["objective"] = body["objective"]
        self.serve()

    def create(self, name="Launch plan", objective=""):
        self.open("#/projects")
        self.page.get_by_label("New project").fill(name)
        if objective:
            self.page.get_by_label("Objective").fill(objective)
        self.page.get_by_role("button", name="Create project").click()

    def test_create_open_rename_and_come_back_without_a_folder(self):
        self.create()
        expect(self.page).to_have_url("https://krino.test/#/projects/9")
        expect(self.page.locator("#project-head h1")).to_have_text("Launch plan")
        head = self.page.locator("#project-head")
        expect(head).to_contain_text("no folder to pick")
        self.assertNotIn("m\\p9", head.inner_text())
        head.locator("[data-project-rename-open]").click()
        head.locator("[data-project-rename-form] input[name=name]").fill("Quiet launch")
        head.get_by_role("button", name="Save").click()
        expect(self.page.locator("#project-head h1")).to_have_text("Quiet launch")
        self.page.locator("#view-project .back").click()
        expect(self.page).to_have_url("https://krino.test/#/projects")
        card = self.page.locator("[data-project-card=\"9\"]")
        expect(card).to_contain_text("Quiet launch")
        expect(card).to_have_attribute("data-project-kind", "logical")
        self.assertNotIn("m\\p9", card.inner_text())
        expect(self.page.locator("[data-project-card=\"1\"]")).to_contain_text("C:\\w")
        card.get_by_role("link", name="Quiet launch").click()
        expect(self.page).to_have_url("https://krino.test/#/projects/9")
        expect(self.page.locator("#project-head h1")).to_have_text("Quiet launch")
        # One identity, one private workspace, and never a folder project made for it.
        self.assertEqual(self.posts.count(("POST", "/api/project-identities")), 1)
        self.assertEqual(self.posts.count(("POST", "/api/project-identities/L9/workspace")), 1)
        self.assertEqual(self.posts.count(("POST", "/api/project-identities/L9")), 1)
        self.assertEqual([p for p in self.posts if p[1] == "/api/projects"], [])

    def test_a_project_made_but_never_opened_is_listed_and_opens_with_one_workspace(self):
        self.logical = {"name": "Idea box", "workspace": False}
        self.serve()
        self.open("#/projects")
        card = self.page.locator("[data-project-card=\"L9\"]")
        expect(card).to_contain_text("Idea box")
        card.get_by_role("button", name="Idea box").click()
        expect(self.page).to_have_url("https://krino.test/#/projects/9")
        expect(self.page.locator("#project-head h1")).to_have_text("Idea box")
        self.assertEqual(self.posts.count(("POST", "/api/project-identities/L9/workspace")), 1)

    def test_a_logical_project_is_a_choice_in_the_project_filter_by_its_name(self):
        self.logical = {"name": "Launch plan", "workspace": True}
        self.serve()
        self.open("#/")
        options = self.page.locator("#project-filter option").all_text_contents()
        self.assertEqual(options, ["All projects", "Launch plan", "W"])
        self.assertNotIn("p9", " ".join(options))

    def test_promoting_into_a_project_made_in_the_ui_uses_its_one_workspace(self):
        self.create()
        expect(self.page).to_have_url("https://krino.test/#/projects/9")
        self.api_post["/api/projects/9/messages/31/promote"] = {"created": True, "task": {
            "id": 30, "code": "T-30", "title": "Plan", "status": "open", "workspace": self.FOLDER, "ready": True,
            "waiting_on": [], "criteria": [], "source_session_id": "asst", "source_message_id": 31,
            "source_message_text": "Plan the launch"}}
        self.open("#/assistant")
        self.page.locator("[data-promote-btn=\"31\"]").click()
        picker = self.page.locator("[data-promote-draft=\"31\"] select")
        self.assertEqual(picker.locator("option").all_inner_texts(), ["Choose a project…", "W", "Launch plan"])
        picker.select_option(label="Launch plan")
        self.page.locator("[data-promote-save=\"planned\"]").click()
        expect(self.page.locator("[data-promote=\"31\"]")).to_contain_text("Made item T-30 in Launch plan")
        self.assertEqual(self.posts.count(("POST", "/api/project-identities/L9/workspace")), 1)
        self.assertIn(("POST", "/api/projects/9/messages/31/promote"), self.posts)

    def test_the_objective_is_the_projects_own_and_survives_rename_and_reopen(self):
        self.create(objective="Ship v1 to ten customers")
        expect(self.page).to_have_url("https://krino.test/#/projects/9")
        self.assertEqual(self.bodies["/api/project-identities"], {"name": "Launch plan", "objective": "Ship v1 to ten customers"})
        head = self.page.locator("#project-head")
        expect(head.locator("[data-project-objective]")).to_have_text("Ship v1 to ten customers")
        head.locator("[data-project-rename-open]").click()
        head.locator("[data-project-rename-form] input[name=name]").fill("Quiet launch")
        head.get_by_role("button", name="Save").click()
        expect(self.page.locator("#project-head h1")).to_have_text("Quiet launch")
        expect(head.locator("[data-project-objective]")).to_have_text("Ship v1 to ten customers")
        # Edit the objective alone: the name stays, the workspace description is never touched.
        head.locator("[data-project-rename-open]").click()
        head.locator("[data-project-rename-form] input[name=objective]").fill("Ship v1 to fifty customers")
        head.get_by_role("button", name="Save").click()
        expect(head.locator("[data-project-objective]")).to_have_text("Ship v1 to fifty customers")
        self.assertEqual(self.bodies["/api/project-identities/L9"], {"name": "Quiet launch", "objective": "Ship v1 to fifty customers"})
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        expect(self.page.locator("#project-head h1")).to_have_text("Quiet launch")
        expect(self.page.locator("#project-head [data-project-objective]")).to_have_text("Ship v1 to fifty customers")
        self.page.locator("#view-project .back").click()
        card = self.page.locator("[data-project-card=\"9\"]")
        expect(card.locator("[data-project-objective]")).to_have_text("Ship v1 to fifty customers")
        self.assertEqual([p for p in self.posts if p[1] == "/api/projects"], [])

    def test_an_unopened_logical_project_alone_is_not_called_no_projects_yet(self):
        self.desk["workspaces"] = []
        self.logical = {"name": "Idea box", "objective": "Find the next bet", "workspace": False}
        self.serve()
        self.api_get["/api/projects"] = (200, {"projects": []})
        self.open("#/projects")
        card = self.page.locator("[data-project-card=\"L9\"]")
        expect(card).to_contain_text("Idea box")
        expect(card.locator("[data-project-objective]")).to_have_text("Find the next bet")
        expect(self.page.locator("#projects-list")).not_to_contain_text("No projects yet")


class GitHubOAuthReturnTests(WorkbenchHarness):
    """#110: the GitHub OAuth return URL has no fragment, and the bare root completes the connection."""

    def setUp(self):
        super().setUp()
        self.context.add_init_script("localStorage.setItem('krino.project', JSON.stringify('C:\\\\w'))")
        self.api_get["/api/connections"] = (200, {"connections": []})
        self.api_get["/api/addons"] = (200, {"addons": [], "available": []})
        self.api_post["/api/connections/oauth/callback"] = {"connection": {"id": "c1", "account_login": "octo"}}

    def callbacks(self):
        return [p for p in self.posts if p[1] == "/api/connections/oauth/callback"]

    def test_the_authorise_request_sends_a_fragmentless_redirect_uri(self):
        self.api_post["/api/connections/oauth/start"] = {"oauth_url": "https://krino.test/?authorised=1#/connections"}
        self.open("#/connections")
        self.page.get_by_role("button", name="Connect GitHub").click()
        dialog = self.page.locator("#connection-connect")
        dialog.get_by_role("tab", name="OAuth").click()
        expect(dialog.locator("code")).to_have_text("https://krino.test/")
        dialog.locator("input[name=client_id]").fill("Ov23-test")
        dialog.get_by_role("button", name="Authorise in GitHub").click()
        expect(self.page).to_have_url("https://krino.test/?authorised=1#/connections")
        self.assertEqual(self.bodies["/api/connections/oauth/start"]["redirect_uri"], "https://krino.test/")
        self.assertNotIn("#", self.bodies["/api/connections/oauth/start"]["redirect_uri"])

    def test_the_bare_root_with_code_and_state_completes_on_connections_and_strips_the_query(self):
        self.open("?code=x&state=y")
        expect(self.page).to_have_url("https://krino.test/#/connections")
        expect(self.page.locator("#view-connections")).to_be_visible()
        self.assertEqual(self.bodies["/api/connections/oauth/callback"], {"state": "y", "code": "x"})
        self.assertEqual(len(self.callbacks()), 1)
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        self.assertEqual(len(self.callbacks()), 1)

    def test_the_legacy_hash_return_still_completes(self):
        self.open("#/connections?code=x&state=y")
        expect(self.page).to_have_url("https://krino.test/#/connections")
        self.assertEqual(self.bodies["/api/connections/oauth/callback"], {"state": "y", "code": "x"})
        self.assertEqual(len(self.callbacks()), 1)

    def test_a_failed_return_also_strips_the_query(self):
        self.api_errors["/api/connections/oauth/callback"] = (400, "BAD_STATE", "State expired")
        self.open("?code=x&state=y")
        expect(self.page).to_have_url("https://krino.test/#/connections")
        self.assertEqual(len(self.callbacks()), 1)


class SendBackNeverAcceptsTests(AcceptedAndReopenedUiTests):
    """#91/#92: Send back from Ready for review is not an acceptance, so nothing says one happened."""

    def test_send_back_from_ready_for_review_shows_no_earlier_accepted_outcome(self):
        self.task.update(status="done", reviewed=False, result="Draft note", owner_session="asst")
        self.desk["needs_you"] = [{**review(5), "title": "Launch note", "result": "Draft note", "project_id": 1}]
        del self.desk["grouped_needs"]

        def server_send_back():
            # The server resumes the same task. It never accepted it, so the projection stays not accepted.
            self.task.update(status="active", reviewed=False, ready=False)
            self.desk["needs_you"] = []
            self.serve()
        self.on_post["/api/tasks/5/action"] = server_send_back
        self.serve()
        self.open("#/inbox")
        card = self.page.locator("#needs-list .need-review", has_text="Launch note")
        card.get_by_role("button", name="Send back…").click()
        card.get_by_label("What should change?").fill("Please fix the date")
        card.get_by_role("button", name="Send back", exact=True).click()
        self.page.wait_for_function("() => !document.querySelector('#needs-list .need-review')")
        self.assertEqual(self.bodies["/api/tasks/5/action"], {"action": "follow_up", "text": "Please fix the date"})
        self.open("#/item/5")
        expect(self.page.locator("#item-detail h1")).to_have_text("Launch note")
        detail = self.page.locator("#item-detail")
        expect(detail.locator('[data-item="accepted"], [data-item="reopened"]')).to_have_count(0)
        expect(detail.locator('[data-msg-kind="acceptance"]')).to_have_count(0)
        for text in ("earlier outcome was accepted", "Accepted the outcome", "Reopened"):
            self.assertNotIn(text, detail.inner_text())


class FoundationsTests(WorkbenchHarness):
    """Shared chrome: connection is silent while live, the sidebar spans the page, the pill uses one vocabulary."""

    def run_events(self, result):
        self.session_events["asst"] = [
            {"id": 1, "type": "RUN_STARTED", "runId": "r1", "at": STAMP},
            {"id": 2, "type": "RUN_FINISHED", "runId": "r1", "at": STAMP, "result": result}]

    def test_a_failed_run_says_it_stopped_and_keeps_the_real_error_in_details(self):
        self.run_events({"exitCode": 1, "error": "ENOENT: spawn failed", "usage": {"input": 12}})
        self.open("#/session/asst")
        line = self.page.locator("#tl-list .tl-run.err")
        expect(line).to_contain_text("The agent stopped before finishing")
        expect(line).not_to_contain_text("exit")
        fold = line.locator("details.disclosure")
        self.assertFalse(fold.evaluate("(e) => e.open"))
        expect(fold.locator("pre")).not_to_be_visible()
        fold.locator("summary").click()
        expect(fold.locator("pre")).to_contain_text("Exit code 1")
        expect(fold.locator("pre")).to_contain_text("ENOENT: spawn failed")
        expect(fold.locator("pre")).to_contain_text("input: 12")

    def test_a_successful_run_has_no_details_fold(self):
        self.run_events({"exitCode": 0})
        self.open("#/session/asst")
        expect(self.page.locator("#tl-list .tl-run.ok")).to_contain_text("Worked")
        expect(self.page.locator("#tl-list .tl-run details")).to_have_count(0)

    def test_a_working_connection_shows_nothing(self):
        self.open("#/")
        expect(self.page.locator("#conn")).to_be_hidden()
        self.assertNotIn("Live", self.page.locator("header.topbar").inner_text())

    def test_the_sidebar_spans_the_full_page_height(self):
        self.page.set_viewport_size({"width": 1440, "height": 500})
        self.open("#/inbox")
        self.assertGreater(self.page.evaluate("document.documentElement.scrollHeight"), 500)
        column = self.page.evaluate("parseFloat(getComputedStyle(document.body, '::before').height)")
        self.assertGreaterEqual(column, self.page.evaluate("document.documentElement.scrollHeight") - 1)
        self.assertEqual(self.page.locator("#rail").bounding_box()["height"], 500)

    def test_status_pills_only_use_the_agreed_words(self):
        self.open("#/")
        words = self.page.evaluate("""async () => {
            const { statusPill } = await import('/ui/modules/components.js');
            return ['needs', 'working', 'queued', 'blocked', 'review', 'planned', 'failed', 'accepted', 'cancelled', 'nonsense']
                .map((k) => statusPill(k).textContent);
        }""")
        self.assertEqual(words, ["Needs you", "Working", "Queued", "Blocked", "Ready for review", "Planned",
                                 "Failed", "Accepted", "Cancelled", "Planned"])


class SessionChatTests(WorkbenchHarness):
    """The conversation screen: one column, a plain transcript, a rounded composer and a title menu of valid actions."""

    def send_after_undo_window(self, action):
        with self.page.expect_response("**/api/assistant/message", timeout=10000):
            action()
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0, timeout=10000)

    def add_mission_session(self, state="idle"):
        # A finished mission waiting for review: status done, not yet accepted.
        self.desk["tasks"].append({"id": 9, "code": "T-9", "title": "Nine", "status": "done", "workspace": "C:\\w",
                                   "done_when": "The checklist is written", "result": "Checklist written"})
        self.desk["sessions"].append({"id": "m1", "agent_id": "writer", "agent_name": "Writer", "name": "T-9 Nine",
                                      "task_id": 9, "state": state, "permissions": "guarded", "status": "idle"})
        self.session_events["m1"] = [
            {"id": 1, "type": "CUSTOM", "name": "krino.prompt", "value": {"kind": "start", "text": "Mission T-7: Seven. Done when: it is checked."}, "at": STAMP}]

    def run_events(self, result, session="asst"):
        self.session_events[session] = [
            {"id": 1, "type": "RUN_STARTED", "runId": "r1", "at": STAMP},
            {"id": 2, "type": "RUN_FINISHED", "runId": "r1", "at": STAMP, "result": result}]

    def test_ctrl_enter_sends_and_plain_enter_inserts_a_newline_by_default(self):
        self.open("#/session/asst")
        composer = self.page.locator("#sv-msg")
        composer.fill("First line")
        composer.press("Enter")
        expect(composer).to_have_value("First line\n")
        self.assertFalse(any(method == "POST" and path == "/api/assistant/message" for method, path in self.posts))
        composer.press("End")
        self.send_after_undo_window(lambda: composer.press("Control+Enter"))
        self.assertIn(("POST", "/api/assistant/message"), self.posts)

    def test_meta_enter_also_sends(self):
        self.open("#/session/asst")
        composer = self.page.locator("#sv-msg")
        composer.fill("Sent from a Mac keyboard")
        self.send_after_undo_window(lambda: composer.press("Meta+Enter"))
        self.assertIn(("POST", "/api/assistant/message"), self.posts)

    def test_enter_sends_only_behind_the_preference_and_shift_enter_still_breaks_the_line(self):
        self.open("#/session/asst")
        composer = self.page.locator("#sv-msg")
        self.page.locator("#sv-pill").click()
        expect(self.page.locator("#sv-pill-pop")).to_be_visible()
        self.page.locator("#sv-enter-sends").check()
        composer.fill("Line one")
        composer.press("Shift+Enter")
        expect(composer).to_have_value("Line one\n")
        self.assertFalse(any(path == "/api/assistant/message" for _, path in self.posts))
        composer.fill("Send by Enter")
        self.send_after_undo_window(lambda: composer.press("Enter"))
        self.assertIn(("POST", "/api/assistant/message"), self.posts)

    def test_composer_pill_names_agent_and_permission_and_opens_the_runtime_popover(self):
        self.open("#/session/asst")
        pill = self.page.locator("#sv-pill")
        expect(pill).to_contain_text("Guarded")
        pop = self.page.locator("#sv-pill-pop")
        expect(pop).to_be_hidden()
        pill.click()
        expect(pop).to_be_visible()
        expect(pop).to_contain_text("Permission")
        expect(pop.get_by_role("button", name="Change for future work…")).to_be_visible()
        expect(self.page.locator("#sv-composer")).not_to_contain_text("Current runtime")
        self.page.keyboard.press("Escape")
        expect(pop).to_be_hidden()

    def test_failed_turn_says_it_stopped_offers_retry_and_keeps_the_real_error_under_details(self):
        self.run_events({"exitCode": 1, "error": "ENOENT: spawn failed", "usage": {"input": 12}})
        self.open("#/session/asst")
        line = self.page.locator("#tl-list .tl-run.err")
        expect(line).to_contain_text("The agent stopped before finishing")
        expect(line.get_by_role("button", name="Retry", exact=True)).to_be_visible()
        fold = line.locator("details.disclosure")
        self.assertFalse(fold.evaluate("(e) => e.open"))
        expect(fold.locator("pre")).not_to_be_visible()
        fold.locator("summary").click()
        expect(fold.locator("pre")).to_contain_text("Exit code 1")
        expect(fold.locator("pre")).to_contain_text("ENOENT: spawn failed")

    def test_a_successful_turn_is_one_worked_for_line_with_its_steps_folded(self):
        self.session_events["asst"] = [
            {"id": 1, "type": "RUN_STARTED", "runId": "r1", "at": STAMP},
            {"id": 2, "type": "TOOL_CALL_START", "toolCallId": "t1", "toolCallName": "read", "run_id": "r1", "at": STAMP},
            {"id": 3, "type": "TOOL_CALL_RESULT", "toolCallId": "t1", "run_id": "r1", "content": "ok", "success": True, "at": STAMP},
            {"id": 4, "type": "RUN_FINISHED", "runId": "r1", "at": "2026-12-05T10:00:12Z", "result": {"exitCode": 0}}]
        self.open("#/session/asst")
        turn = self.page.locator("#tl-list details.tl-steps")
        expect(turn.locator(":scope > summary")).to_contain_text("Worked for 12s · 1 step")
        self.assertFalse(turn.evaluate("(e) => e.open"))
        expect(self.page.locator("#tl-list")).not_to_contain_text("Started")
        expect(self.page.locator("#tl-list > .tl-run.ok")).to_have_count(0)
        expect(self.page.locator("#tl-list .tl-run.err")).to_have_count(0)

    def test_a_user_message_is_a_bubble_without_a_you_header(self):
        self.session_events["asst"] = [
            {"id": 1, "type": "CUSTOM", "name": "krino.operator_message", "value": {"text": "Hello there"}, "at": STAMP}]
        self.open("#/session/asst")
        bubble = self.page.locator("#tl-list .tl-msg.prompt")
        expect(bubble).to_contain_text("Hello there")
        self.assertEqual(bubble.locator(".tl-msg-head").count(), 0)
        self.assertEqual(self.page.locator("#tl-list .who", has_text="You").count(), 0)

    def test_generated_request_stays_out_of_the_transcript_and_opens_from_the_menu(self):
        self.add_mission_session()
        self.open("#/session/m1")
        expect(self.page.locator("#tl-list")).not_to_contain_text("Mission T-7")
        self.page.locator("#sv-head summary[aria-label='More actions']").click()
        self.page.locator("#sv-head").get_by_role("button", name="View original request").click()
        original = self.page.locator("#sv-original")
        expect(original).to_be_visible()
        expect(original).to_contain_text("Mission T-7: Seven")

    def test_title_menu_offers_only_valid_actions_for_a_ready_mission(self):
        self.add_mission_session()
        self.open("#/session/m1")
        expect(self.page.locator("#sv-head .pill")).to_contain_text("Ready for review")
        menu = self.page.locator("#sv-head .sv-menu-list")
        self.page.locator("#sv-head summary[aria-label='More actions']").click()
        expect(menu.get_by_role("button", name="Cancel mission…")).to_be_visible()
        expect(menu.get_by_role("button", name="Stop", exact=True)).to_have_count(0)
        expect(menu.get_by_role("button", name="Start a fresh conversation")).to_have_count(0)
        expect(menu.get_by_role("button", name="Reopen")).to_have_count(0)

    def test_stop_is_the_title_action_while_working_and_not_in_the_menu(self):
        self.add_mission_session(state="running")
        self.open("#/session/m1")
        head = self.page.locator("#sv-head")
        expect(head.locator(".sv-actions").get_by_role("button", name="Stop", exact=True)).to_be_visible()
        expect(head.get_by_role("button", name="Resume", exact=True)).to_have_count(0)
        self.page.locator("#sv-head summary[aria-label='More actions']").click()
        expect(self.page.locator("#sv-head .sv-menu-list").get_by_role("button", name="Stop", exact=True)).to_have_count(0)

    def test_no_horizontal_scroll_on_a_phone_width(self):
        self.add_mission_session()
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.open("#/session/m1")
        self.assertLessEqual(self.overflow(), 0)


    def tool_turn_events(self, session="asst"):
        self.session_events[session] = [
            {"id": 1, "type": "RUN_STARTED", "runId": "r1", "at": STAMP},
            {"id": 2, "type": "TOOL_CALL_START", "toolCallId": "t1", "toolCallName": "read", "run_id": "r1", "at": STAMP},
            {"id": 3, "type": "TOOL_CALL_RESULT", "toolCallId": "t1", "run_id": "r1", "content": "ok", "success": True, "at": STAMP},
            {"id": 4, "type": "RUN_FINISHED", "runId": "r1", "at": "2026-12-05T10:00:12Z", "result": {"exitCode": 0}}]

    def test_a_resume_prompt_is_reachable_as_a_collapsed_disclosure(self):
        self.add_mission_session()
        self.session_events["m1"].append({"id": 9, "type": "CUSTOM", "name": "krino.prompt", "at": STAMP,
                                          "value": {"kind": "resume", "text": "Resume: check the checklist again"}})
        self.open("#/session/m1")
        disclosure = self.page.locator("#tl-list details.tl-prompt-more")
        expect(disclosure.locator("summary")).to_contain_text("Show prompt")
        expect(disclosure.locator("summary")).to_contain_text("Resume")
        self.assertFalse(disclosure.evaluate("(e) => e.open"))
        disclosure.locator("summary").click()
        expect(disclosure).to_contain_text("Resume: check the checklist again")

    def test_the_primary_title_action_follows_the_state(self):
        self.add_mission_session()
        self.desk["needs_you"].append(flat({**review(9), "session_id": "m1"}))
        self.open("#/session/m1")
        head = self.page.locator("#sv-head")
        expect(head.locator("[data-primary='review']")).to_have_text("Jump to result")
        expect(head.get_by_role("button", name="Resume", exact=True)).to_have_count(0)
        head.locator("[data-primary='review']").click()
        expect(self.page.locator("#sv-needs .need-review")).to_be_in_viewport()

    def test_access_and_questions_each_offer_their_own_title_action(self):
        self.add_mission_session()
        self.desk["needs_you"] = [{"kind": "approval", "approval_id": "ap1", "decision_id": "dap", "scope_kind": "dir_access",
                                   "target": "C:\\work", "reason": "Needs the folder", "agent_id": "writer", "task_id": 9,
                                   "session_id": "m1", "workspace_id": 1, "created_at": STAMP}]
        self.open("#/session/m1")
        expect(self.page.locator("#sv-head [data-primary='approval']")).to_have_text("Review access")
        self.desk["needs_you"] = [{"kind": "questions", "set_id": "s9", "round": 1, "title": "Pick", "session_id": "m1",
                                   "created_at": STAMP, "questions": [{"id": "a", "headline": "Which one?",
                                                                       "choices": [{"id": "x", "label": "Option X"}]}]}]
        self.open("#/session/m1")
        expect(self.page.locator("#sv-head [data-primary='questions']")).to_have_text("Answer")

    def test_title_menu_entries_appear_only_when_valid(self):
        self.add_mission_session()
        self.open("#/session/m1")
        self.page.locator("#sv-head summary[aria-label='More actions']").click()
        menu = self.page.locator("#sv-head .sv-menu-list")
        expect(menu.get_by_role("button", name="Attempt details and evidence")).to_be_visible()
        expect(menu.get_by_role("button", name="Change agent or permission")).to_be_visible()
        expect(menu.get_by_role("button", name="Cancel mission…")).to_be_visible()
        expect(menu.get_by_role("link", name="Open current conversation")).to_have_count(0)
        expect(menu.get_by_role("button", name="Retry GitHub update")).to_have_count(0)
        expect(menu.get_by_role("button", name=re.compile("^Reopen"))).to_have_count(0)
        task = next(t for t in self.desk["tasks"] if t["id"] == 9)
        task.update(acceptance={"accepted": True, "accepted_at": STAMP, "accepted_by": "Pat",
                                "accepted_outcome": {"outcome": "Checklist written"}},
                    tracker={"writeback": {"state": "failed", "label": "GitHub update failed"}},
                    owner_session="other")
        self.page.reload()
        self.page.locator("#sv-head summary[aria-label='More actions']").click()
        menu = self.page.locator("#sv-head .sv-menu-list")
        expect(menu.get_by_role("button", name="Retry GitHub update")).to_be_visible()
        expect(menu.get_by_role("button", name=re.compile("^Reopen"))).to_be_visible()
        expect(menu.get_by_role("link", name="Open current conversation")).to_be_visible()
        expect(menu.get_by_role("button", name="Cancel mission…")).to_have_count(0)

    def test_hide_tools_lives_in_the_turn_disclosure(self):
        self.tool_turn_events()
        self.open("#/session/asst")
        turn = self.page.locator("#tl-list details.tl-steps")
        turn.locator(":scope > summary").click()
        box = turn.locator(".tl-hide-tools input")
        expect(box).to_be_visible()
        box.check()
        expect(self.page.locator(".sv-timeline")).to_have_class(re.compile("hide-tools"))
        expect(turn.locator(".tl-tool").first).to_be_hidden()
        expect(turn.locator(":scope > summary")).to_be_visible()

    def test_runtime_facts_leave_the_title_and_the_activity_fold_appears_only_with_content(self):
        self.open("#/session/asst")
        expect(self.page.locator("#sv-activity-fold")).to_be_hidden()
        head = self.page.locator("#sv-head")
        expect(head).not_to_contain_text("default model")
        expect(head).not_to_contain_text("Guarded")
        self.page.locator("#sv-pill").click()
        expect(self.page.locator("#sv-pill-pop [data-runtime-pills]")).to_contain_text("Model")


    def test_the_reconnecting_banner_shows_only_while_the_stream_is_down(self):
        # The harness answers the stream request with plain JSON, so a real EventSource errors at an arbitrary
        # moment and flips the banner on its own. Swap in a silent one: only the test drives the live state.
        self.page.add_init_script(
            "window.EventSource = class { constructor() { this.readyState = 0; } close() {} addEventListener() {} };"
            " window.EventSource.CLOSED = 2;")
        self.open("#/session/asst")
        banner = self.page.locator("#tl-live")
        def set_live(state, reason=""):
            self.page.evaluate("([state, reason]) => import('/ui/modules/session.js').then((m) => m.setLive(state, reason))", [state, reason])
        set_live("on")
        expect(banner).to_be_hidden()
        set_live("connecting")
        expect(banner).to_be_hidden()
        set_live("ended")
        expect(banner).to_be_hidden()
        set_live("off", "Live stream went quiet — retrying.")
        expect(banner).to_be_visible()
        expect(banner).to_have_text("Reconnecting…")
        set_live("on")
        expect(banner).to_be_hidden()


class AnswerFollowUpSettingTests(WorkbenchHarness):
    """#11: the agent setting that makes grouped answers re-ask when unclear, on by default, saved with the agent."""

    def setUp(self):
        super().setUp()
        self.coder = {"id": "coder", "name": "Coder", "role": "Codes", "mode": "fresh", "tool": "copilot",
                      "permissions": "guarded", "follow_up_on_unclear_answers": True}
        self.desk["agents"].append(self.coder)
        self.api_get["/api/agents/coder"] = (200, {"agent": self.coder, "preview": {}, "missions": [], "sessions": []})

    def test_ask_again_toggle_defaults_on_and_persists_when_switched_off(self):
        self.open("#/agents/coder")
        form = self.page.locator("#ae-form")
        toggle = form.get_by_label("Ask again when an answer is unclear", exact=True)
        expect(toggle).to_be_checked()
        toggle.uncheck()
        form.get_by_role("button", name="Save", exact=True).click()
        self.assertEqual(self.bodies["/api/agents/coder"], {"follow_up_on_unclear_answers": False})
        # The server keeps the value; a fresh load shows it switched off.
        self.coder["follow_up_on_unclear_answers"] = False
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        expect(self.page.locator("#ae-form").get_by_label("Ask again when an answer is unclear", exact=True)).not_to_be_checked()

class SettingsFormsTests(WorkbenchHarness):
    """Settings layout: a left sub-nav, capped forms and lists, CLIs as rows, advanced items behind disclosures."""

    SECTIONS = ("personalization", "models", "clis", "defaults", "access", "advanced")

    def test_sub_nav_sits_beside_the_section_and_stacks_its_sections(self):
        self.open("#/settings/defaults")
        nav = self.page.locator("#settings-tabs")
        body = self.page.locator("#sp-defaults")
        expect(nav).to_be_visible()
        expect(body).to_be_visible()
        nav_box, body_box = nav.bounding_box(), body.bounding_box()
        self.assertLess(nav_box["x"] + nav_box["width"], body_box["x"])
        tops = [self.page.locator(f"#st-{s}").bounding_box() for s in self.SECTIONS]
        self.assertTrue(all(abs(t["x"] - tops[0]["x"]) < 1 for t in tops))
        self.assertTrue(all(a["y"] < b["y"] for a, b in zip(tops, tops[1:])))
        self.page.locator("#st-access").click()
        expect(self.page.locator("#sp-access")).to_be_visible()
        expect(self.page.locator("#sp-defaults")).to_be_hidden()
        self.assertEqual(self.page.locator("#st-access").get_attribute("aria-selected"), "true")
        self.page.set_viewport_size({"width": 390, "height": 844})
        mobile = [self.page.locator(f"#st-{s}").bounding_box() for s in self.SECTIONS[:2]]
        self.assertLess(abs(mobile[0]["y"] - mobile[1]["y"]), 1)
        self.assertLess(mobile[0]["x"], mobile[1]["x"])

    def test_form_and_list_panels_stay_within_their_caps_at_1440(self):
        self.open("#/settings/defaults")
        form = self.page.locator("#sp-defaults")
        expect(form).to_be_visible()
        form_width = form.bounding_box()["width"]
        self.assertGreater(form_width, 600)
        self.assertLessEqual(form_width, 720.5)
        self.page.locator("#st-clis").click()
        lists = self.page.locator("#sp-clis")
        expect(lists).to_be_visible()
        list_width = lists.bounding_box()["width"]
        self.assertLessEqual(list_width, 960.5)

    def test_advanced_claude_print_block_is_a_closed_disclosure(self):
        self.open("#/settings/advanced")
        box = self.page.locator("#claude-print-box")
        expect(box.locator("summary")).to_contain_text("Claude Code print")
        self.assertFalse(box.evaluate("(e) => e.open"))
        expect(self.page.locator("#form-clis input[name=generic_executable]")).to_be_hidden()
        box.locator("summary").click()
        expect(self.page.locator("#form-clis input[name=generic_executable]")).to_be_visible()

    def test_mcp_steer_and_extra_deny_rules_are_closed_disclosures(self):
        self.open("#/settings/advanced")
        mcp = self.page.locator("#mcp-disclosure")
        deny = self.page.locator("#deny-disclosure")
        self.assertFalse(mcp.evaluate("(e) => e.open"))
        self.assertFalse(deny.evaluate("(e) => e.open"))
        expect(self.page.locator("textarea[name=extra_deny]")).to_be_hidden()
        self.assertEqual(self.page.get_by_text("Extra deny rules", exact=True).count(), 1)
        deny.locator("summary").click()
        expect(self.page.locator("textarea[name=extra_deny]")).to_be_visible()

    def test_each_cli_is_one_row_with_its_path_under_details(self):
        self.desk["settings"]["generic_harness"] = None
        self.api_get["/api/settings"] = (200, {**self.desk["settings"], "machine_choices": [], "runtimes": [
            {"id": "copilot-local", "name": "GitHub Copilot", "driver": "copilot", "config": {}, "status": {}, "models": []}]})
        self.open("#/settings/clis")
        row = self.page.locator("#runtimes-list .cli-row").filter(has_text="GitHub Copilot")
        expect(row).to_be_visible()
        expect(row).not_to_contain_text("auto-detected")
        self.assertFalse(row.locator("details").evaluate("(e) => e.open"))
        row.locator("details summary").click()
        expect(row.locator("details")).to_contain_text("found automatically on this computer")


class GitHubProjectsSetupTests(WorkbenchHarness):
    """GitHub Projects setup in the UI: map a board, choose the Result field, link an item, and plain refusals."""

    SENTENCE = ("This connection can’t write to that board. Ask the board owner for write access or choose another connection.")
    BOARDS = [{"project_id": "PVT_1", "number": 7, "title": "Pilot", "url": "https://github.com/users/octo/projects/7"},
              {"project_id": "PVT_2", "number": 8, "title": "Roadmap", "url": "https://github.com/users/octo/projects/8"}]
    FIELDS = [{"id": "PVTF_t", "name": "Result", "data_type": "TEXT", "usable": True},
              {"id": "PVTF_s", "name": "Status", "data_type": "SINGLE_SELECT", "usable": False}]

    def mapped(self, result_field=None):
        board = {"project_id": "PVT_1", "owner": "octo", "number": 7, "title": "Pilot",
                 "url": "https://github.com/users/octo/projects/7", "draft_only": False,
                 "reverify_required": False, "result_field": result_field}
        return {**self.conn, "board": board}

    def setUp(self):
        super().setUp()
        self.desk["settings"].update(onboarding_state="applied", agent_seeding="starters")
        self.conn = {"auth_kind": "oauth", "repos": [], "workspace_id": 1, "id": "c1", "display_name": "Live one",
                     "account_login": "octo", "status": "active", "last_verified_at": STAMP, "board": None}
        self.api_get["/api/connections"] = (200, {"connections": [self.conn]})
        self.api_get["/api/connections/c1"] = (200, {"connection": self.conn, "agents": []})
        self.api_get["/api/connections/c1/boards"] = (200, {"boards": self.BOARDS})
        self.api_get["/api/connections/c1/board/fields"] = (200, {"fields": self.FIELDS})
        self.api_get["/api/connections/c1/board/items"] = (200, {"items": [
            {"id": "PVTI_1", "type": "DRAFT_ISSUE", "content_type": "DraftIssue", "title": "Write the launch note"},
            {"id": "PVTI_2", "type": "ISSUE", "content_type": "Issue", "title": "Fix the importer"}], "truncated": False})
        self.api_get["/api/addons"] = (200, {"available": [], "addons": []})
        self.task = {"id": 5, "code": "T-5", "title": "Launch note", "status": "done", "workspace": "C:\\w", "ready": False,
                     "waiting_on": [], "parent_id": None, "owner_session": None, "auto": False, "reviewed": False, "criteria": [],
                     "latest_verdict": None, "agent_id": "coder", "agent_name": "Coder", "brief": "", "done_when": "A launch note is published",
                     "updated_at": STAMP, "acceptance": {"accepted": False, "accepted_by": None, "accepted_at": None, "accepted_outcome": None,
                                                         "latest_verdict": None, "reopened": False, "earlier_accepted_outcome": None,
                                                         "attempt_count": 0, "history_count": 0, "latest_attempt": None}}
        self.desk["tasks"] = [self.task]
        self.desk["agents"].append({"id": "coder", "name": "Coder", "role": "Engineer"})
        self.desk["needs_you"] = []
        self.desk["grouped_needs"] = []
        self.api_get["/api/tasks/5"] = (200, {"task": self.task, "subtasks": [], "messages": [], "evidence": []})
        self.api_get["/api/tasks/5/attempts"] = (200, {"task_id": 5, "attempt_count": 0, "history": [], "latest_attempt": None, "attempts": []})
        self.api_get["/api/tasks/5/tracker"] = (200, {"tracker": {"linked": False}})

    def open_connection(self):
        self.api_get["/api/connections"] = (200, {"connections": [self.conn]})
        self.api_get["/api/connections/c1"] = (200, {"connection": self.conn, "agents": []})
        self.open("#/connections")
        self.page.locator("#connections-list article.card").filter(has_text="Live one").get_by_role("button", name="Details").click()
        return self.page.locator('[data-board-setup="c1"]')

    def test_map_a_board_from_the_boards_the_connection_can_see(self):
        section = self.open_connection()
        select = section.locator("select[name=board]")
        expect(select.locator("option")).to_have_count(3)
        select.select_option("PVT_2")
        self.api_post["/api/connections/c1/board"] = {"connection": self.mapped(), "board": {}}
        section.get_by_role("button", name="Link this board", exact=True).click()
        self.assertEqual(self.bodies["/api/connections/c1/board"], {"project_id": "PVT_2"})
        expect(section.locator("[data-board-linked]")).to_contain_text("Pilot")
        expect(section.locator("[data-board-linked]")).to_contain_text("#7")

    def test_choose_the_result_field_from_the_board_text_fields(self):
        self.conn = self.mapped()
        section = self.open_connection()
        expect(section.locator("[data-result-field]")).to_have_text("No Result field chosen yet.")
        select = section.locator("select[name=result_field]")
        expect(select.locator("option")).to_have_count(2)
        expect(select.locator("option", has_text="Status")).to_have_count(0)
        select.select_option("PVTF_t")
        self.api_post["/api/connections/c1/board/result-field"] = {"result_field": {
            "connection_id": "c1", "project_id": "PVT_1", "field_id": "PVTF_t", "field_name": "Result"}}
        section.get_by_role("button", name="Save Result field").click()
        self.assertEqual(self.bodies["/api/connections/c1/board/result-field"], {"field_id": "PVTF_t"})
        expect(section.locator("[data-result-field]")).to_have_text("Results are written to “Result”.")

    def test_link_an_item_from_the_more_menu(self):
        self.conn = self.mapped()
        self.api_get["/api/connections"] = (200, {"connections": [self.conn]})
        self.api_post["/api/tasks/5/tracker"] = {"tracker": {"linked": True, "connection_id": "c1", "item_id": "PVTI_2"}}
        self.open("#/item/5")
        self.page.locator('[data-item="more"] summary').click()
        self.page.get_by_role("menuitem", name="Link to GitHub item").click()
        dialog = self.page.locator("#task-github-link")
        expect(dialog).to_be_visible()
        dialog.locator("select[name=connection]").select_option("c1")
        expect(dialog.locator("select[name=item] option")).to_have_count(3)
        dialog.locator("select[name=item]").select_option("PVTI_2")
        dialog.get_by_role("button", name="Link item", exact=True).click()
        self.assertEqual(self.bodies["/api/tasks/5/tracker"], {"connection_id": "c1", "item_id": "PVTI_2"})
        expect(dialog).not_to_be_visible()

    def test_a_refused_item_link_shows_the_plain_sentence_and_keeps_the_code_under_details(self):
        self.conn = self.mapped()
        self.api_get["/api/connections"] = (200, {"connections": [self.conn]})
        self.api_errors["/api/tasks/5/tracker"] = (409, "TRACKER_ITEM_TAKEN", "Another task tracks that item")
        self.open("#/item/5")
        self.page.locator('[data-item="more"] summary').click()
        self.page.get_by_role("menuitem", name="Link to GitHub item").click()
        dialog = self.page.locator("#task-github-link")
        dialog.locator("select[name=connection]").select_option("c1")
        expect(dialog.locator("select[name=item] option")).to_have_count(3)
        dialog.locator("select[name=item]").select_option("PVTI_1")
        dialog.get_by_role("button", name="Link item", exact=True).click()
        notice = dialog.locator('[data-refusal="TRACKER_ITEM_TAKEN"]')
        expect(notice.locator("[data-refusal-text]")).to_have_text("Another task already tracks that GitHub item. Choose a different item.")
        self.assertNotIn("TRACKER_ITEM_TAKEN", notice.inner_text())
        expect(notice.locator("[data-refusal-code]")).not_to_be_visible()
        notice.get_by_text("Details").click()
        expect(notice.locator("[data-refusal-code]")).to_have_text("TRACKER_ITEM_TAKEN")

    def test_a_refused_board_mapping_shows_the_plain_sentence_not_the_code(self):
        section = self.open_connection()
        expect(section.locator("select[name=board] option")).to_have_count(3)
        section.locator("select[name=board]").select_option("PVT_1")
        self.api_errors["/api/connections/c1/board"] = (403, "BOARD_ACCESS_DENIED", "Board write was refused")
        section.get_by_role("button", name="Link this board", exact=True).click()
        notice = section.locator('[data-refusal="BOARD_ACCESS_DENIED"]')
        expect(notice.locator("[data-refusal-text]")).to_have_text(self.SENTENCE)
        self.assertNotIn("BOARD_ACCESS_DENIED", notice.inner_text())
        expect(notice.locator("[data-refusal-code]")).not_to_be_visible()
        notice.get_by_text("Details").click()
        expect(notice.locator("[data-refusal-code]")).to_have_text("BOARD_ACCESS_DENIED")
        expect(notice).to_contain_text("Board write was refused")

    def test_every_refusal_code_the_backend_returns_has_a_plain_sentence(self):
        root = pathlib.Path(__file__).resolve().parents[1]
        codes = set()
        def non_test(rel):
            text = (root / rel).read_text(encoding="utf-8")
            cut = text.find("#[cfg(test)]\nmod tests")
            return text[:cut] if cut != -1 else text

        # Board, tracker and connection modules: every code they raise literally.
        for rel in ["src/store/board.rs", "src/store/tracker.rs", "src/web/tracker.rs",
                    "src/store/connections.rs", "src/github/mod.rs"]:
            text = non_test(rel)
            codes.update(re.findall(r'(?:board_err|Error::new)\(\s*[^,()]+,\s*"([A-Z][A-Z_]*[A-Z])"', text))
            codes.update(re.findall(r'\b[45]\d\d,\s*"([A-Z][A-Z_]*[A-Z])"', text))
            # The helpers carry their code: not_found() is NOT_FOUND, bad() is BAD_REQUEST.
            if re.search(r"\bnot_found\(", text):
                codes.add("NOT_FOUND")
            if re.search(r"\bbad\(", text):
                codes.add("BAD_REQUEST")
        # The task lookup on the tracker path (store/tasks.rs) is only checked for its helper code.
        if re.search(r"\bnot_found\(", non_test("src/store/tasks.rs")):
            codes.add("NOT_FOUND")
        # The operator gate's refusals (web/mod.rs), read from the function body.
        web = (root / "src/web/mod.rs").read_text(encoding="utf-8")
        start = web.index("\nfn operator(")
        codes.update(re.findall(r'"([A-Z][A-Z_]*[A-Z])"', web[start:web.index("\n}\n", start)]))
        self.assertIn("BOARD_ACCESS_DENIED", codes, "the code scan found the board refusals")
        self.assertTrue({"NOT_FOUND", "UNAUTHORIZED", "FORBIDDEN"} <= codes, "the helper and operator codes were found")
        copy_src = (root / "ui/modules/copy.js").read_text(encoding="utf-8")
        table = copy_src[copy_src.index("export const REFUSAL = {"):]
        table = table[:table.index("\n};")]
        entries = dict(re.findall(r"^\s+([A-Z][A-Z_]*[A-Z]): '([^']+)',$", table, re.M))
        self.assertEqual(sorted(codes - set(entries)), [], "backend refusal codes with no plain sentence in copy.js")
        self.assertTrue(all(len(v) > 20 and "_" not in v for v in entries.values()), "every sentence reads as plain words")

if __name__ == "__main__":
    unittest.main()
