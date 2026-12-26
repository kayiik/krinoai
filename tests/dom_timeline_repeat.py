"""DOM tests: identical consecutive system events render once with a count."""
import unittest

from dom_workbench import STAMP, WorkbenchHarness
from playwright.sync_api import expect

REPEATED_TITLE = "The same event was recorded more than once"


def err(i, msg="boom", at=STAMP):
    return {"id": i, "type": "RUN_ERROR", "message": msg, "at": at}


def sys_prompt(i, text="Keep going"):
    return {"id": i, "type": "CUSTOM", "name": "krino.prompt", "at": STAMP,
            "value": {"kind": "mission", "text": text}}


def said(i, text):
    return {"id": i, "type": "CUSTOM", "name": "krino.operator_message", "value": {"text": text}, "at": STAMP}


def reply(text="Done"):
    return [{"id": "m1-s", "type": "TEXT_MESSAGE_START", "messageId": "m1", "role": "assistant", "at": STAMP},
            {"id": "m1-c", "type": "TEXT_MESSAGE_CONTENT", "messageId": "m1", "delta": text, "at": STAMP},
            {"id": "m1-e", "type": "TEXT_MESSAGE_END", "messageId": "m1", "at": STAMP}]


class TimelineRepeatTests(WorkbenchHarness):
    def setUp(self):
        super().setUp()
        self.desk["sessions"].append({"id": "t1", "name": "Chat", "origin": "launched", "state": "idle",
                                      "status": "idle", "workspace": "C:\\w"})

    def test_identical_failures_render_once_with_a_count(self):
        self.session_events["t1"] = [err(1), err(2)]
        self.open("#/session/t1")
        rows = self.page.locator("#tl-list .tl-run.err")
        expect(rows).to_have_count(1)
        expect(rows.locator(":scope > .tl-repeat")).to_have_text("×2")

    def test_different_failures_are_kept(self):
        self.session_events["t1"] = [err(1, "a"), err(2, "b")]
        self.open("#/session/t1")
        expect(self.page.locator("#tl-list .tl-run.err")).to_have_count(2)
        expect(self.page.locator("#tl-list .tl-repeat")).to_have_count(0)

        self.session_events["t1"] = [err(1), err(2, at="2026-12-05T10:05:00Z")]
        self.open("#/session/t1")
        expect(self.page.locator("#tl-list .tl-run.err")).to_have_count(2)

    def test_identical_generated_prompts_render_once_with_a_count(self):
        self.session_events["t1"] = [sys_prompt(1), sys_prompt(2)]
        self.open("#/session/t1")
        expect(self.page.locator("#tl-list .tl-note.tl-generated")).to_have_count(1)
        badge = self.page.locator("#tl-list .tl-note.tl-generated > .tl-repeat")
        expect(badge).to_have_text("×2")
        self.assertEqual(badge.get_attribute("title"), REPEATED_TITLE)

    def test_different_or_separated_generated_prompts_are_kept(self):
        self.session_events["t1"] = [sys_prompt(1, "a"), sys_prompt(2, "b")]
        self.open("#/session/t1")
        expect(self.page.locator("#tl-list .tl-note.tl-generated")).to_have_count(2)

        self.session_events["t1"] = [sys_prompt(1), *reply(), sys_prompt(3)]
        self.open("#/session/t1")
        expect(self.page.locator("#tl-list .tl-note.tl-generated")).to_have_count(2)

    def test_repeated_messages_from_the_person_are_two_turns(self):
        self.session_events["t1"] = [said(1, "Status?"), said(2, "Status?")]
        self.open("#/session/t1")
        expect(self.page.locator("#tl-list .tl-msg.prompt:not(.sys)")).to_have_count(2)
        expect(self.page.locator("#tl-list .tl-repeat")).to_have_count(0)

    def test_repeated_generated_prompt_fits_a_phone_width(self):
        self.session_events["t1"] = [sys_prompt(1), sys_prompt(2)]
        self.open("#/session/t1")
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.assertEqual(self.overflow(), 0)


if __name__ == "__main__":
    unittest.main()
