"""The item page opens on the chat shell: one title bar, the primary action, an overflow menu, no header card."""

import re
import unittest

from dom_workbench import STAMP, WorkbenchHarness
from playwright.sync_api import expect


class ItemTitleBarTests(WorkbenchHarness):
    FOLDER = "C:\\w"

    def setUp(self):
        super().setUp()
        self.task = {"id": 5, "code": "T-5", "title": "Launch note", "status": "done", "workspace": self.FOLDER, "ready": False,
                     "waiting_on": [], "parent_id": None, "owner_session": "s-a", "auto": False, "reviewed": False, "criteria": [],
                     "latest_verdict": None, "agent_id": "coder", "agent_name": "Coder", "tool": "copilot", "model": "gpt-5.1",
                     "brief": "RAW PROMPT: write the launch note", "done_when": "A launch note is published", "updated_at": STAMP,
                     "acceptance": {"accepted": False, "accepted_by": None, "accepted_at": None, "accepted_outcome": None, "latest_verdict": None,
                                    "reopened": False, "earlier_accepted_outcome": None, "attempt_count": 1, "history_count": 0, "latest_attempt": None}}
        self.attempts = {"task_id": 5, "attempt_count": 1, "history": [], "latest_attempt": None, "attempts": [
            {"id": 1, "task_id": 5, "attempt_no": 1, "run_id": 101, "status": "succeeded", "started_at": "2026-12-05T10:01:00Z",
             "ended_at": "2026-12-05T10:01:30Z", "result": "Launch note drafted.", "error": None}]}
        self.desk["tasks"] = [self.task]
        self.desk["agents"].append({"id": "coder", "name": "Coder", "role": "Engineer"})
        self.desk["sessions"].append({"id": "s-a", "agent_id": "coder", "agent_name": "Coder", "state": "stopped", "workspace": self.FOLDER})
        self.desk["needs_you"] = []
        self.desk["grouped_needs"] = []
        self.api_get["/api/projects/1"] = (200, {"project": {"id": 1, "path": self.FOLDER, "name": "W"}, "missions": [self.task]})
        self.serve()

    def serve(self):
        self.api_get["/api/tasks/5"] = (200, {"task": self.task, "subtasks": [], "messages": [], "evidence": []})
        self.api_get["/api/tasks/5/attempts"] = (200, self.attempts)

    def open_menu(self):
        self.page.locator(".item-titlebar [data-item=\"more\"] summary").click()

    def test_the_header_is_one_title_bar_without_a_card(self):
        self.open("#/item/5")
        bar = self.page.locator("#item-detail .item-titlebar")
        expect(bar).to_have_count(1)
        expect(bar.locator("h1[data-item=\"title\"]")).to_have_text("Launch note")
        expect(bar.locator("[data-status=\"review\"]")).to_have_text("Ready for review")
        expect(bar.locator(".item-head-actions")).to_have_count(1)
        expect(self.page.locator("#item-detail .item-head.card")).to_have_count(0)
        expect(self.page.locator("#item-detail section.card.panel")).to_have_count(0)
        expect(self.page.locator("#item-detail [data-item=\"thread\"]")).to_have_count(1)

    def test_the_column_is_720_wide_at_1440_and_fits_390(self):
        self.open("#/item/5")
        expect(self.page.locator("#item-detail .item-titlebar")).to_be_visible()
        view = self.page.locator("#view-item").bounding_box()
        area = self.page.locator("#view-item").locator("xpath=..").bounding_box()
        self.assertLessEqual(view["width"], 720)
        # The column is centred in the content area beside the sidebar, not in the whole window.
        self.assertLessEqual(abs((view["x"] + view["width"] / 2) - (area["x"] + area["width"] / 2)), 2)
        self.page.set_viewport_size({"width": 390, "height": 844})
        expect(self.page.locator("#item-detail .item-titlebar")).to_be_visible()
        self.assertTrue(self.page.evaluate("document.documentElement.scrollWidth <= innerWidth"))
        self.assertLessEqual(self.page.locator("#item-detail .item-titlebar").bounding_box()["x"] + self.page.locator("#item-detail .item-titlebar").bounding_box()["width"], 390)

    def test_the_primary_action_follows_the_state(self):
        self.open("#/item/5")
        review = self.page.locator(".item-head-actions [data-item=\"review\"]")
        expect(review).to_be_visible()
        expect(review).to_have_text("Review and decide in the Inbox")
        expect(review).to_have_attribute("href", re.compile(r"#/inbox\?project=1$"))
        expect(self.page.locator("[data-item=\"start\"]")).to_have_count(0)
        self.task.update(status="open", owner_session=None, auto=False, ready=True)
        self.serve()
        self.page.reload()
        start = self.page.locator(".item-head-actions [data-item=\"start\"]")
        expect(start).to_be_visible()
        expect(start).to_have_text("Start")
        expect(self.page.locator("[data-item=\"review\"]")).to_have_count(0)
        expect(self.page.locator(".item-titlebar [data-status]")).to_have_text("Planned")
        self.task["acceptance"]["accepted"] = True
        self.task["status"] = "done"
        self.serve()
        self.page.reload()
        expect(self.page.locator("[data-item=\"start\"]")).to_have_count(0)
        expect(self.page.locator("[data-item=\"review\"]")).to_have_count(0)

    def test_the_overflow_menu_holds_manage_and_the_conversation_link(self):
        self.open("#/item/5")
        summary = self.page.locator(".item-titlebar [data-item=\"more\"] summary")
        expect(summary).to_have_attribute("aria-label", "More actions")
        expect(self.page.locator("[data-item=\"manage\"]")).to_be_hidden()
        expect(self.page.locator("[data-item=\"conversation\"]")).to_be_hidden()
        summary.click()
        expect(self.page.locator("[data-item=\"manage\"]")).to_be_visible()
        expect(self.page.locator("[data-item=\"conversation\"]")).to_be_visible()
        expect(self.page.locator("[data-item=\"conversation\"]")).to_have_attribute("href", "#/session/s-a")
        expect(self.page.locator("[data-item=\"link-github\"]")).to_be_visible()
        self.page.locator("[data-item=\"manage\"]").click()
        expect(self.page.locator("#dlg-task")).to_be_visible()
        expect(self.page.locator("[data-item=\"more\"]")).not_to_have_attribute("open", "")

    def test_without_a_conversation_the_menu_omits_the_link(self):
        self.task["owner_session"] = None
        self.serve()
        self.open("#/item/5")
        self.open_menu()
        expect(self.page.locator("[data-item=\"conversation\"]")).to_have_count(0)
        expect(self.page.locator("[data-item=\"manage\"]")).to_be_visible()

    def test_the_header_no_longer_repeats_the_conversation_link(self):
        self.open("#/item/5")
        expect(self.page.locator("#item-detail .item-meta")).not_to_contain_text("Open the current conversation")
        expect(self.page.locator("[data-item=\"who\"]")).to_have_text("Assigned to Coder")

    def test_the_thread_and_the_original_request_still_render(self):
        self.open("#/item/5")
        expect(self.page.locator("#item-detail [data-msg-kind=\"attempt\"]")).to_have_count(1)
        self.page.locator("#item-detail .item-request summary").click()
        expect(self.page.locator("#item-detail")).to_contain_text("RAW PROMPT: write the launch note")
