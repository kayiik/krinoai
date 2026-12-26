"""Item thread DOM tests: system notices linked to an item appear in its thread; other mail does not.

Drives the real ui/ files in Chromium against stubbed /api responses, like dom_workbench.py.
"""
import unittest

from playwright.sync_api import expect

from dom_workbench import WorkbenchHarness


def notice(id, at, subject, body, folder):
    return {"id": id, "at": at, "from": "system", "from_session": None, "to_session": None, "to": "all",
            "to_task": None, "subject": subject, "body": body, "workspace": folder}


class ItemSystemNoticeTests(WorkbenchHarness):
    """System notices about an item are cards in its thread; other system mail is not shown there."""

    FOLDER = "C:\\w"

    def attempt(self, no, status, started, ended, **extra):
        base = {"id": no, "task_id": 5, "attempt_no": no, "run_id": 100 + no, "status": status,
                "started_at": started, "ended_at": ended, "result": None, "error": None}
        return {**base, **extra}

    def setUp(self):
        super().setUp()
        self.task = {"id": 5, "code": "T-5", "title": "Weekly note", "status": "done", "workspace": self.FOLDER, "ready": False,
                     "waiting_on": [], "parent_id": None, "owner_session": "s-a", "auto": False, "reviewed": False, "criteria": [],
                     "latest_verdict": None, "agent_id": "coder", "agent_name": "Coder", "tool": "copilot", "model": "gpt-5.1",
                     "brief": "RAW PROMPT: write the weekly note", "done_when": "A weekly note is published", "updated_at": "2026-12-05T10:00:00Z",
                     "acceptance": {"accepted": False, "accepted_by": None, "accepted_at": None, "accepted_outcome": None, "latest_verdict": None,
                                    "reopened": False, "earlier_accepted_outcome": None, "attempt_count": 2, "history_count": 0, "latest_attempt": None}}
        self.attempts = {"task_id": 5, "attempt_count": 2, "history": [], "latest_attempt": None, "attempts": [
            self.attempt(1, "failed", "2026-12-05T10:01:00Z", "2026-12-05T10:01:30Z", error="native run 101 ended failed"),
            self.attempt(2, "succeeded", "2026-12-05T10:03:00Z", "2026-12-05T10:03:30Z", result="Weekly note drafted and saved.")]}
        self.mail = []
        self.desk["tasks"] = [self.task]
        self.desk["agents"].append({"id": "coder", "name": "Coder", "role": "Engineer"})
        self.desk["sessions"].append({"id": "s-a", "agent_id": "coder", "agent_name": "Coder", "state": "stopped", "workspace": self.FOLDER})
        self.desk["needs_you"] = []
        self.desk["grouped_needs"] = []
        self.serve()

    def serve(self):
        self.api_get["/api/tasks/5"] = (200, {"task": self.task, "subtasks": [], "messages": self.mail, "evidence": []})
        self.api_get["/api/tasks/5/attempts"] = (200, self.attempts)

    def thread(self):
        return self.page.locator("#item-detail [data-item=\"thread\"]")

    def notice(self, id, at, subject, body):
        return notice(id, at, subject, body, self.FOLDER)

    def test_a_linked_notice_is_a_card_in_the_thread(self):
        self.mail = [self.notice(9, "2026-12-05T10:02:00Z", "Routine result: Weekly note (T-5)", "RAW NOTICE BODY")]
        self.serve()
        self.open("#/item/5")
        card = self.thread().locator("[data-msg=\"mail:9\"]")
        expect(card).to_have_count(1)
        expect(card).to_have_attribute("data-msg-kind", "notice")
        expect(card).to_contain_text("Routine result: Weekly note")
        expect(card).to_contain_text("Krino")
        expect(card).to_contain_text("Update")
        self.assertFalse(card.locator("details").evaluate("(e) => e.open"))
        self.assertNotIn("RAW NOTICE BODY", self.page.locator("#item-detail").inner_text())
        card.locator("summary").click()
        expect(self.page.locator("#item-detail")).to_contain_text("RAW NOTICE BODY")

    def test_a_notice_sits_in_time_order_between_attempts(self):
        self.mail = [self.notice(9, "2026-12-05T10:02:00Z", "Routine result: Weekly note (T-5)", "RAW NOTICE BODY")]
        self.serve()
        self.open("#/item/5")
        notice_box = self.thread().locator("[data-msg=\"mail:9\"]").bounding_box()
        first = self.thread().locator("[data-msg=\"attempt:1\"]").bounding_box()
        second = self.thread().locator("[data-msg=\"attempt:2\"]").bounding_box()
        self.assertGreater(notice_box["y"], first["y"])
        self.assertLess(notice_box["y"], second["y"])

    def test_a_person_message_with_no_recipient_is_still_not_shown(self):
        self.mail = [{**self.notice(11, "2026-12-05T10:02:00Z", "Heads up", "x"), "from": "operator"}]
        self.serve()
        self.open("#/item/5")
        expect(self.thread().locator("[data-msg=\"mail:11\"]")).to_have_count(0)

    def test_direct_mission_mail_still_shows(self):
        self.mail = [{"id": 2, "at": "2026-12-05T10:02:10Z", "from": "operator", "from_session": None, "to_task": 5, "to": "T-5",
                      "subject": "", "body": "Please keep it short.", "workspace": self.FOLDER}]
        self.serve()
        self.open("#/item/5")
        expect(self.thread().locator("[data-msg-kind=\"message\"]")).to_have_count(1)

    def test_a_long_notice_subject_fits_at_390(self):
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.mail = [self.notice(9, "2026-12-05T10:02:00Z", "W" * 300, "body")]
        self.serve()
        self.open("#/item/5")
        expect(self.thread().locator("[data-msg=\"mail:9\"]")).to_have_count(1)
        fits = self.page.evaluate("() => document.documentElement.scrollWidth <= window.innerWidth")
        self.assertTrue(fits)


if __name__ == "__main__":
    unittest.main()
