"""DOM tests: the header project filter is not shown on the Assistant page."""
import unittest

from dom_workbench import STAMP, WorkbenchHarness
from playwright.sync_api import expect


class AssistantScopeTests(WorkbenchHarness):
    def setUp(self):
        super().setUp()
        self.desk["workspaces"] = [{"id": 1, "name": "W", "path": "C:\\w"}, {"id": 2, "name": "V", "path": "C:\\v"}]
        self.api_get["/api/projects/2"] = (200, {"project": self.desk["workspaces"][1], "missions": [], "channel": [], "messages": [], "memory": []})
        self.session_events = {"asst": [{"id": 31, "type": "CUSTOM", "name": "krino.operator_message", "value": {"text": "Plan the launch"}, "at": STAMP}]}

    def choose_v(self):
        self.open("#/")
        self.page.locator("#project-filter").select_option("C:\\v")

    def test_the_assistant_header_has_no_project_filter(self):
        self.choose_v()
        self.page.evaluate("location.hash = '#/assistant'")
        expect(self.page.locator("#scope")).to_be_hidden()
        expect(self.page.locator("#project-filter")).to_be_hidden()
        self.page.set_viewport_size({"width": 390, "height": 844})
        expect(self.page.locator("#scope")).to_be_hidden()
        expect(self.page.locator("#project-filter")).to_be_hidden()

    def test_the_filter_returns_with_its_choice_after_leaving_the_assistant(self):
        self.test_the_assistant_header_has_no_project_filter()
        self.page.evaluate("location.hash = '#/'")
        expect(self.page.locator("#scope")).to_be_visible()
        expect(self.page.locator("#project-filter")).to_have_value("C:\\v")

    def test_the_filter_stays_on_other_pages(self):
        for fragment in ["#/missions", "#/inbox", "#/projects/2"]:
            self.open(fragment)
            expect(self.page.locator("#scope")).to_be_visible()

    def test_the_make_item_picker_starts_empty_whatever_the_filter(self):
        self.choose_v()
        self.page.evaluate("location.hash = '#/assistant'")
        self.page.locator('[data-promote-btn="31"]').click()
        draft = self.page.locator('[data-promote-draft="31"]')
        expect(draft.locator("select[name=project]")).to_have_value("")
        expect(draft.locator("select[name=project] option").first).to_have_text("Choose a project…")
        draft.locator('[data-promote-save="planned"]').click()
        expect(draft.locator("[data-promote-error]")).to_contain_text("Choose the project")
        self.assertFalse([p for _, p in self.posts if "promote" in p])


if __name__ == "__main__":
    unittest.main()
