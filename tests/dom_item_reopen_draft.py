"""A reopened item says its new result is a draft until it is accepted; the earlier accepted result stays on record."""

import re

from dom_workbench import STAMP, WorkbenchHarness
from playwright.sync_api import expect


class ItemReopenDraftTests(WorkbenchHarness):
    FOLDER = "C:\\w"
    EARLIER = "Published at /notes/5"

    def setUp(self):
        super().setUp()
        self.task = {"id": 5, "code": "T-5", "title": "Launch note", "status": "done", "workspace": self.FOLDER, "ready": False,
                     "waiting_on": [], "parent_id": None, "owner_session": "s-a", "auto": False, "reviewed": False, "criteria": [],
                     "latest_verdict": None, "agent_id": "coder", "agent_name": "Coder", "tool": "copilot", "model": "gpt-5.1",
                     "brief": "RAW PROMPT: write the launch note", "done_when": "A launch note is published", "updated_at": STAMP,
                     "acceptance": {"accepted": False, "accepted_by": None, "accepted_at": None, "accepted_outcome": None, "latest_verdict": None,
                                    "reopened": False, "earlier_accepted_outcome": None, "attempt_count": 1, "history_count": 0, "latest_attempt": None}}
        self.attempts = {"task_id": 5, "attempt_count": 2, "history": [], "latest_attempt": None, "attempts": [
            {"id": 1, "task_id": 5, "attempt_no": 1, "run_id": 101, "status": "succeeded", "started_at": "2026-12-05T10:01:00Z",
             "ended_at": "2026-12-05T10:01:30Z", "result": self.EARLIER, "error": None},
            {"id": 2, "task_id": 5, "attempt_no": 2, "run_id": 102, "status": "succeeded", "started_at": "2026-12-05T10:05:00Z",
             "ended_at": "2026-12-05T10:05:30Z", "result": "Second draft", "error": None}]}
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
        self.api_get["/api/tasks/5/tracker"] = (200, {"tracker": {"linked": True, "result_field": {"name": "Result"},
                                                                  "writeback": {"state": "saved", "label": "Accepted · saved to GitHub"}}})

    def reopen(self, status, accepted=False):
        self.task["status"] = status
        self.task["acceptance"].update(accepted=False, accepted_outcome=None, reopened=True,
                                       earlier_accepted_outcome={"outcome": self.EARLIER}, attempt_count=2)
        self.attempts["history"] = [{"result": self.EARLIER, "outcome": self.EARLIER, "accepted_by": "Pat",
                                     "accepted_at": "2026-12-05T10:02:00Z", "reopened_at": "2026-12-05T10:03:00Z",
                                     "ended_reason": "reopened", "reopen_direction": "Check the payout screens", "current": False}]
        self.serve()

    def test_a_reopened_item_with_a_new_result_says_it_is_a_draft(self):
        self.reopen("done")
        self.open("#/item/5")
        reopened = self.page.locator("#item-detail [data-item=\"reopened\"]")
        expect(reopened).to_have_attribute("data-reopened", "draft")
        expect(reopened).to_have_text("Reopened. The new result is a draft until you accept it. The earlier accepted result stays on record: Published at /notes/5")
        expect(self.page.locator("[data-status=review]")).to_have_text("Ready for review")
        expect(self.page.locator("[data-item=review]")).to_be_visible()

    def test_a_reopened_item_still_working_says_so(self):
        self.reopen("active")
        next(s for s in self.desk["sessions"] if s["id"] == "s-a")["state"] = "running"
        self.serve()
        self.open("#/item/5")
        reopened = self.page.locator("#item-detail [data-item=\"reopened\"]")
        expect(reopened).to_have_attribute("data-reopened", "working")
        expect(reopened).to_have_text(re.compile(r"^Reopened\. Working on a new result\. The earlier accepted result stays on record: Published at /notes/5$"))
        expect(self.page.locator("[data-msg-kind=\"attempt\"] .chip").filter(has_text="Draft")).to_have_count(0)

    def test_only_the_latest_attempt_is_marked_as_the_draft(self):
        self.reopen("done")
        self.open("#/item/5")
        expect(self.page.locator("[data-msg=\"attempt:2\"] .item-msg-head .chip")).to_have_text("Draft")
        expect(self.page.locator("[data-msg=\"attempt:1\"] .item-msg-head .chip")).to_have_text("Attempt")

    def test_a_draft_is_neither_accepted_nor_written_to_github(self):
        self.reopen("done")
        self.open("#/item/5")
        expect(self.page.locator("#item-detail [data-item=\"accepted\"]")).to_have_count(0)
        expect(self.page.locator("#item-detail [data-item=\"writeback\"]")).to_have_count(0)
        expect(self.page.locator("#item-detail [data-act=\"reopen\"]")).to_have_count(0)
        self.assertFalse([p for _, p in self.posts if p.endswith("/tracker/retry")])

    def test_accepting_the_new_result_removes_the_draft_wording(self):
        self.reopen("done")
        self.task.update(status="done", reviewed=True)
        self.task["acceptance"].update(accepted=True, accepted_by="Pat", accepted_at=STAMP,
                                       accepted_outcome={"outcome": "Second draft"}, reopened=False, earlier_accepted_outcome=None)
        self.serve()
        self.open("#/item/5")
        expect(self.page.locator("#item-detail [data-item=\"accepted\"]")).to_contain_text("Accepted by Pat")
        expect(self.page.locator("#item-detail [data-item=\"reopened\"]")).to_have_count(0)
        expect(self.page.locator("[data-msg-kind=\"attempt\"] .chip").filter(has_text="Draft")).to_have_count(0)
        expect(self.page.locator("[data-msg-kind=\"acceptance\"]")).to_have_count(2)

    def test_a_reopen_without_earlier_text_ends_the_line(self):
        self.reopen("done")
        self.task["acceptance"]["earlier_accepted_outcome"] = {}
        self.serve()
        self.open("#/item/5")
        expect(self.page.locator("#item-detail [data-item=\"reopened\"]")).to_have_text(
            "Reopened. The new result is a draft until you accept it. The earlier accepted result stays on record.")

    def test_the_reopened_line_wraps_at_390(self):
        self.reopen("done")
        self.task["acceptance"]["earlier_accepted_outcome"] = {"outcome": "a" * 400}
        self.serve()
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.open("#/item/5")
        expect(self.page.locator("#item-detail [data-item=\"reopened\"]")).to_be_visible()
        self.assertTrue(self.page.evaluate("document.documentElement.scrollWidth <= innerWidth"))
