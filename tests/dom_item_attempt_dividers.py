"""Each attempt of an item is opened by a quiet divider; a reopen between attempts names its direction there."""

from dom_workbench import STAMP, WorkbenchHarness
from playwright.sync_api import expect

LATER = "2026-12-05T10:02:45Z"


class ItemAttemptDividerTests(WorkbenchHarness):
    FOLDER = "C:\\w"

    def setUp(self):
        super().setUp()
        self.task = {"id": 5, "code": "T-5", "title": "Launch note", "status": "done", "workspace": self.FOLDER, "ready": False,
                     "waiting_on": [], "parent_id": None, "owner_session": "s-a", "auto": False, "reviewed": False, "criteria": [],
                     "latest_verdict": None, "agent_id": "coder", "agent_name": "Coder", "tool": "copilot", "model": "gpt-5.1",
                     "brief": "RAW PROMPT: write the launch note", "done_when": "A launch note is published", "updated_at": STAMP,
                     "acceptance": {"accepted": False, "accepted_by": None, "accepted_at": None, "accepted_outcome": None, "latest_verdict": None,
                                    "reopened": False, "earlier_accepted_outcome": None, "attempt_count": 3, "history_count": 0, "latest_attempt": None}}
        self.attempts = {"task_id": 5, "attempt_count": 3, "history": [], "latest_attempt": None, "attempts": [
            {"id": 1, "task_id": 5, "attempt_no": 1, "run_id": 101, "status": "failed", "started_at": "2026-12-05T10:01:00Z",
             "ended_at": "2026-12-05T10:01:30Z", "result": None, "error": "Tool timed out"},
            {"id": 2, "task_id": 5, "attempt_no": 2, "run_id": 102, "status": "cancelled", "started_at": "2026-12-05T10:02:00Z",
             "ended_at": "2026-12-05T10:02:30Z", "result": None, "error": None},
            {"id": 3, "task_id": 5, "attempt_no": 3, "run_id": 103, "status": "succeeded", "started_at": "2026-12-05T10:03:00Z",
             "ended_at": "2026-12-05T10:03:30Z", "result": "Launch note drafted.", "error": None}]}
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

    def reopen_between_attempts(self, direction):
        self.attempts["history"] = [{"result": "x", "outcome": "Published", "accepted_by": "Pat", "accepted_at": "2026-12-05T10:00:30Z",
                                     "reopened_at": LATER, "ended_reason": "reopened", "reopen_direction": direction, "current": False}]
        self.serve()

    def test_each_attempt_of_a_multi_attempt_item_has_a_divider(self):
        self.open("#/item/5")
        dividers = self.page.locator("[data-msg-kind=\"divider\"]")
        expect(dividers).to_have_count(3)
        for n in (1, 2, 3):
            expect(dividers.nth(n - 1)).to_have_text(f"Attempt {n}")
        divider1 = self.page.locator("[data-attempt=\"1\"]").bounding_box()
        card1 = self.page.locator("[data-msg=\"attempt:1\"]").bounding_box()
        self.assertLess(divider1["y"], card1["y"])
        for n in (1, 2, 3):
            divider = self.page.locator(f"[data-attempt=\"{n}\"]").bounding_box()
            card = self.page.locator(f"[data-msg=\"attempt:{n}\"]").bounding_box()
            self.assertLess(divider["y"], card["y"])
            if n > 1:
                prev = self.page.locator(f"[data-msg=\"attempt:{n - 1}\"]").bounding_box()
                self.assertGreater(divider["y"], prev["y"])

    def test_a_single_attempt_has_no_divider_and_no_prefix(self):
        self.attempts["attempts"] = [dict(self.attempts["attempts"][2], id=1, attempt_no=1)]
        self.attempts["attempt_count"] = 1
        self.serve()
        self.open("#/item/5")
        expect(self.page.locator("[data-msg-kind=\"divider\"]")).to_have_count(0)
        expect(self.page.locator("[data-msg=\"attempt:1\"] [data-msg-part=\"summary\"]")).to_have_text("Finished and reported a result.")

    def test_the_attempt_summary_no_longer_repeats_the_number(self):
        self.open("#/item/5")
        expect(self.page.locator("[data-msg=\"attempt:3\"] [data-msg-part=\"summary\"]")).to_have_text("Finished and reported a result.")

    def test_a_reopen_between_attempts_puts_its_direction_in_the_divider(self):
        self.reopen_between_attempts("Check the payout screens")
        self.open("#/item/5")
        expect(self.page.locator("[data-attempt=\"3\"]")).to_have_text("Attempt 3 · reopened with: “Check the payout screens”")
        expect(self.page.locator("[data-attempt=\"1\"]")).to_have_text("Attempt 1")
        expect(self.page.locator("[data-attempt=\"2\"]")).to_have_text("Attempt 2")

    def test_a_reopen_without_a_direction_says_only_reopened(self):
        self.reopen_between_attempts("")
        self.open("#/item/5")
        expect(self.page.locator("[data-attempt=\"3\"]")).to_have_text("Attempt 3 · reopened")

    def test_a_long_direction_wraps_at_390(self):
        direction = ("Check the payout screens for every region and currency, " * 6)[:300]
        self.reopen_between_attempts(direction)
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.open("#/item/5")
        text = self.page.locator("[data-attempt=\"3\"]").inner_text()
        self.assertTrue(text.startswith("Attempt 3 · reopened with: “"))
        self.assertTrue(text.endswith("…”"))
        self.assertLess(len(text), 160)
        self.assertTrue(self.page.evaluate("document.documentElement.scrollWidth <= innerWidth"))

    def test_the_thread_still_has_one_card_per_attempt_and_acceptance_entries(self):
        self.reopen_between_attempts("Check the payout screens")
        self.open("#/item/5")
        expect(self.page.locator("[data-msg-kind=\"attempt\"]")).to_have_count(3)
        expect(self.page.locator("[data-msg-kind=\"acceptance\"]")).to_have_count(2)
        expect(self.page.locator("[data-item=\"attempts\"]")).to_contain_text("3 attempts so far. They are all part of this one item.")
