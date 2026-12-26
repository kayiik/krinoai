"""Settings polish: the empty watches card is hidden and the top-level Advanced disclosures are boxed."""
from dom_workbench import STAMP, WorkbenchHarness
from playwright.sync_api import expect


class SettingsPolishTests(WorkbenchHarness):
    def style(self, locator, prop):
        return locator.evaluate("(e, p) => getComputedStyle(e)[p]", prop)

    def active_watch(self):
        self.desk["watches"] = [{"id": "w1", "task_id": 7, "status": "active", "triggers": ["done"], "created_at": STAMP}]

    def test_the_watches_card_is_hidden_when_there_are_no_active_watches(self):
        self.desk["watches"] = []
        self.open("#/settings/advanced")
        expect(self.page.locator("#watches-card")).to_be_hidden()
        self.assertEqual(self.page.get_by_text("No active watches.").count(), 0)
        expect(self.page.get_by_role("heading", name="Assistant watches")).to_be_hidden()
        self.desk["watches"] = [{"id": "w1", "task_id": 7, "status": "triggered", "triggers": ["done"], "created_at": STAMP}]
        self.page.reload()
        expect(self.page.locator("#conn")).to_have_attribute("data-state", "live")
        expect(self.page.locator("#watches-card")).to_be_hidden()
        expect(self.page.get_by_role("heading", name="Assistant watches")).to_be_hidden()

    def test_the_watches_card_shows_with_an_active_watch(self):
        self.active_watch()
        self.open("#/settings/advanced")
        expect(self.page.locator("#watches-card")).to_be_visible()
        expect(self.page.get_by_role("heading", name="Assistant watches")).to_be_visible()
        expect(self.page.locator("#watches-list")).to_contain_text("T-7")

    def test_advanced_disclosures_are_boxed_like_the_other_cards(self):
        self.open("#/settings/advanced")
        reference = self.page.locator("#form-advanced")
        expect(reference).to_be_visible()
        for viewport in ({"width": 1440, "height": 900}, {"width": 390, "height": 844}):
            self.page.set_viewport_size(viewport)
            ref_width = reference.bounding_box()["width"]
            for sel in ("#mcp-disclosure", "#claude-print-box"):
                box = self.page.locator(sel)
                expect(box).to_be_visible()
                self.assertEqual(self.style(box, "borderTopWidth"), "1px", sel)
                self.assertEqual(self.style(box, "backgroundColor"), self.style(reference, "backgroundColor"), sel)
                self.assertEqual(self.style(box, "borderTopLeftRadius"), self.style(reference, "borderTopLeftRadius"), sel)
                self.assertGreaterEqual(float(self.style(box, "paddingLeft").replace("px", "")), 16, sel)
                self.assertLess(abs(box.bounding_box()["width"] - ref_width), 1, sel)
            self.assertEqual(self.overflow(), 0, viewport)

    def test_nested_disclosures_stay_unboxed(self):
        self.active_watch()
        self.open("#/settings/advanced")
        for sel in ("#deny-disclosure", "#watches-technical"):
            self.assertEqual(self.style(self.page.locator(sel), "borderTopWidth"), "0px", sel)

    def test_boxed_disclosures_still_open_and_close(self):
        self.open("#/settings/advanced")
        box = self.page.locator("#mcp-disclosure")
        self.page.locator("#mcp-disclosure summary").click()
        self.assertTrue(box.evaluate("(e) => e.open"))
        self.page.locator("#mcp-disclosure summary").click()
        self.assertFalse(box.evaluate("(e) => e.open"))
