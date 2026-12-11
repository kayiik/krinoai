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
from urllib.parse import unquote, urlsplit

from playwright.sync_api import expect, sync_playwright

ROOT = pathlib.Path(os.environ.get("KRINO_UI_ROOT") or pathlib.Path(__file__).resolve().parents[1])
STAMP = "2026-12-05T10:00:00Z"
RAIL = ["Home", "Inbox", "Missions", "Workflows", "Agents", "Projects", "Add-ons", "Settings", "Glossary"]
MIME = {".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".json": "application/json"}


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
            route.fulfill(json={"session": session, "events": [], "output": [], "runs": []})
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
        expect(self.page.locator("#conn")).to_contain_text("Live")

    def overflow(self):
        return self.page.evaluate("document.documentElement.scrollWidth - document.documentElement.clientWidth")

class WorkbenchTests(WorkbenchHarness):
    def send_after_undo_window(self, action=None):
        with self.page.expect_response("**/api/assistant/message", timeout=10000):
            (action or self.page.locator("#sv-send").click)()
        if "/api/assistant/message" not in self.api_errors:
            expect(self.page.locator("#pending-sends .toast")).to_have_count(0, timeout=10000)

    def test_rail_has_nine_destinations_and_arrow_navigation(self):
        self.open()
        links = self.page.locator("#rail a.rail-link")
        self.assertEqual(links.count(), 9)
        for i, name in enumerate(RAIL):
            self.assertIn(name, links.nth(i).inner_text())
        expect(links.nth(0)).to_have_attribute("aria-current", "page")
        links.nth(0).focus()
        self.page.keyboard.press("ArrowDown")
        expect(links.nth(1)).to_be_focused()
        self.page.keyboard.press("End")
        expect(links.nth(8)).to_be_focused()
        links.nth(1).click()
        expect(self.page).to_have_url("https://krino.test/#/inbox")
        expect(links.nth(1)).to_have_attribute("aria-current", "page")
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
        self.open()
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
        self.open()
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
        self.open()
        composer = self.page.locator("#sv-msg")
        composer.fill("Ask @wr")
        expect(self.page.locator("[data-composer-picker='sv-msg']")).to_be_visible()
        self.send_after_undo_window(lambda: composer.press("Control+Enter"))
        expect(composer).to_have_value("")
        self.assertEqual(self.bodies["/api/assistant/message"]["text"], "Ask @wr")
        expect(self.page.locator("[data-composer-refs='sv-msg'] > *")).to_have_count(0)

    def test_composer_mentions_keep_each_catalog_type_and_id_in_the_request(self):
        self.desk["addons"] = [{"id": "engineering", "name": "Engineering pack", "kind": "pack"}]
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
        composer = self.page.locator("#sv-msg")
        composer.fill("Do not lose this follow-up")
        self.send_after_undo_window()
        expect(composer).to_have_value("Do not lose this follow-up")
        expect(self.page.locator("[data-composer-error='sv-msg']")).to_contain_text("20 current queued messages")

    def test_home_shows_real_assistant_conversation_without_creating_it(self):
        self.open()
        expect(self.page.locator("#view-session")).to_be_visible()
        expect(self.page.locator("#sv-msg")).to_be_visible()
        expect(self.page.locator("#sec-ask")).to_be_hidden()
        expect(self.page.locator("#inspector")).to_be_visible()
        expect(self.page.locator("#insp-needs")).to_contain_text("Needs you")
        expect(self.page.locator("#insp-working")).to_contain_text("Working now")
        self.assertEqual(self.page.locator("#inspector [role=tab]").count(), 0)
        writes = [p for p in self.posts if not p[1].endswith("/stream-ticket")]
        self.assertEqual(writes, [], "Viewing Home must not create or message the assistant")

    def test_home_without_assistant_offers_ask_and_stays_read_only(self):
        self.desk["assistant"] = None
        self.desk["sessions"] = []
        self.open()
        expect(self.page.locator("#ask-input")).to_be_visible()
        self.assertEqual(self.posts, [])
        self.page.locator("#ask-input").fill("hello")
        self.send_after_undo_window(self.page.locator("#ask-send").click)
        self.page.wait_for_function("true")
        expect(self.page.locator("#ask-input")).to_be_visible()
        self.assertEqual([p for p in self.posts if p[1] == "/api/assistant/message"],
                         [("POST", "/api/assistant/message")])

    def test_inspector_collapses_and_remembers(self):
        self.open()
        toggle = self.page.locator("#inspector-toggle")
        toggle.click()
        expect(self.page.locator("#inspector-body")).to_be_hidden()
        self.page.reload()
        expect(self.page.locator("#conn")).to_contain_text("Live")
        expect(self.page.locator("#inspector-body")).to_be_hidden()
        self.page.locator("#inspector-toggle").click()
        expect(self.page.locator("#inspector-body")).to_be_visible()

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
        for fragment, root in (("#/", "#sv-needs"), ("#/session/asst", "#sv-needs"), ("#/inbox", "#needs-list")):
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

    def test_answering_on_home_posts_and_unlocks_the_review(self):
        self.answer_flow("#/", "#sv-needs")

    def test_answering_in_the_session_view_posts_and_unlocks_the_review(self):
        self.answer_flow("#/session/asst", "#sv-needs")

    def test_answering_in_the_inbox_posts_and_unlocks_the_review(self):
        self.answer_flow("#/inbox", "#needs-list")

    def test_stale_flat_review_never_inherits_another_decisions_blockers(self):
        # The flat card is a newer review of the same mission than the grouped projection knows.
        self.desk["needs_you"] = [flat({**self.blocked, "review_identity": "wf-7-newer"}), flat(self.free)]
        for fragment, root in (("#/", "#sv-needs"), ("#/session/asst", "#sv-needs")):
            with self.subTest(fragment=fragment):
                self.open(fragment)
                expect(self.accept(root, "T-7")).to_be_enabled()
                expect(self.page.locator(f"{root} [id^='lock-']")).to_have_count(0)

    def test_a_blocker_without_text_still_explains_the_lock(self):
        self.blocked["accept_blocked_by"] = [{"kind": "unfinished_work", "id": "x"}]
        self.open("#/")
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

    def test_working_now_shows_running_steps_without_a_poll(self):
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "running",
                                        "steps": [{"step_key": "build", "status": "working"}]}]
        self.open()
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
        self.open()
        self.page.locator("#ask-input, #sv-msg").first.focus()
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
            for fragment in ("#/", "#/inbox", "#/missions"):
                self.open(fragment)
                self.assertLessEqual(self.overflow(), 0, f"{fragment} overflows at {width}px")
            expect(self.page.locator("#rail a.rail-link").first).to_be_visible()
            expect(self.page.locator("#btn-jump")).to_be_visible()

    def test_touch_targets_and_reduced_motion_on_narrow_screens(self):
        self.page.emulate_media(reduced_motion="reduce")
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.open()
        box = self.page.locator("#rail a.rail-link").first.bounding_box()
        self.assertGreaterEqual(box["height"], 44)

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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        expect(section).to_contain_text("Run 23 · step plan · attempt 2")
        expect(section.get_by_role("link", name="Run 23")).to_have_attribute("href", "#/workflow-run/r1")
        expect(section).to_contain_text("Route: small")
        expect(section).to_contain_text("file bare: out/bare.md")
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
        expect(section).to_contain_text("attempt 1")
        expect(section).to_contain_text("file doc: out/plan.md")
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
        section = self.open_mission("T-24").locator(".task-sec", has_text="Deliverables")
        expect(section).to_contain_text("Route: full")
        expect(section).to_contain_text("file doc: <b>out.md</b>")
        self.assertEqual(section.locator("b").count(), 0)
        expect(section.get_by_role("button", name="Choose a local file to preview")).to_have_count(0)

    def test_home_run_details_drop_stale_data_and_offer_a_retry(self):
        run = self.graph_run()
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "running", "updated_at": 1,
                                        "steps": [{"id": 3, "step_key": "spec", "status": "running", "attempt": 2}]}]
        good = self.api_get["/api/workflow-runs/r1"]
        self.api_get["/api/workflow-runs/r1"] = (503, {"error": {"code": "DOWN", "message": "offline"}})
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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
        self.open()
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


if __name__ == "__main__":
    unittest.main()
