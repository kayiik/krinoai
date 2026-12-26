"""Conversation composer copy: a freeform conversation never presents itself as a mission."""
import re
import unittest

from dom_workbench import WorkbenchHarness
from playwright.sync_api import expect


class ConversationCopyTests(WorkbenchHarness):
    def setUp(self):
        super().setUp()
        self.api_get["/api/projects/1"] = (200, {
            "project": self.desk["workspaces"][0], "missions": [], "channel": [], "messages": [], "memory": []})

    def open_conversation(self):
        self.open("#/projects/1")
        self.page.get_by_role("tab", name="Conversations", exact=True).click()
        self.page.locator("#project-conversation-add").click()
        expect(self.page.locator("#dlg-new")).to_be_visible()

    def assert_conversation_copy(self):
        expect(self.page.locator(".home-team-title")).to_be_hidden()
        expect(self.page.locator("#nw-lead")).to_have_attribute("aria-label", "Conversation agent")
        expect(self.page.locator("#new-title")).to_have_text("New conversation")
        expect(self.page.locator("#nw-brief-label")).to_have_text("Message")
        expect(self.page.locator("#nw-convo")).to_have_text("Start conversation")
        expect(self.page.locator("#nw-start")).to_be_hidden()
        expect(self.page.locator("#nw-board")).to_be_hidden()
        text = self.page.locator("#dlg-new").inner_text()
        self.assertIsNone(re.search(r"\bmission\b", text, re.I), text)

    def test_conversation_form_has_no_mission_wording(self):
        self.open_conversation()
        self.assert_conversation_copy()
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.assert_conversation_copy()

    def test_mission_form_keeps_its_team_heading(self):
        self.open("#/")
        expect(self.page.locator("#home-brief .home-team-title")).to_be_visible()
        expect(self.page.locator("#home-brief .home-team-title")).to_have_text("Your team for this mission")
        expect(self.page.locator("#nw-inbox-step")).to_be_visible()

    def test_assistant_step_is_hidden_in_a_conversation_everywhere(self):
        self.open("#/")
        steps = self.page.locator("#home-brief .home-assistant-step")
        self.assertGreater(steps.count(), 0)
        self.page.evaluate("import('/modules/work.js').then(m => m.setComposeMode(null, '', true))")
        expect(steps.first).to_be_hidden()
        self.assertEqual(self.page.locator("#home-brief .home-assistant-step:visible").count(), 0)
        self.page.evaluate("import('/modules/work.js').then(m => m.setComposeMode(null, '', false))")
        expect(steps.first).to_be_visible()


if __name__ == "__main__":
    unittest.main()
