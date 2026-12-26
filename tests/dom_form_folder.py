from dom_workbench import STAMP, WorkbenchHarness
from playwright.sync_api import expect


class FormFolderTests(WorkbenchHarness):
    """A chosen project fixes the folder; the routine and workflow dialogs stop asking for it."""

    def setUp(self):
        super().setUp()
        self.workspace = self.desk["workspaces"][0]["path"]
        self.desk["agents"].append({"id": "writer", "name": "Writer", "tool": "agency", "model": "m"})
        self.desk["settings"]["default_agent"] = "writer"
        self.desk["routines"].append({
            "id": "r1", "name": "Weekly", "workspace_id": 1, "workspace": self.workspace,
            "agent": "writer", "agent_id": "writer", "revision": 1, "enabled": True,
            "mission": {"title": "Report", "brief": "Summarise", "done_when": "Done", "priority": "p2"},
            "repeat": {"kind": "interval", "every_minutes": 60}, "conversation": "fresh",
            "pause_after_failures": 3, "next_run_at": STAMP})
        self.api_get["/api/projects/1"] = (200, {"project": self.desk["workspaces"][0], "missions": [],
                                                  "channel": [], "messages": [], "memory": []})

    def test_editing_a_routine_shows_no_folder_field(self):
        self.open("#/projects/1")
        self.page.locator("#project-more-toggle").click()
        self.page.get_by_role("tab", name="Routines").click()
        self.page.locator("#project-routines").get_by_role("button", name="Edit").first.click()
        editor = self.page.locator("#routine-editor")
        expect(editor.get_by_label("Project folder")).to_have_count(0)
        expect(editor.get_by_label("Name")).to_be_visible()
        expect(editor.get_by_label("Name")).to_have_value("Weekly")
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.assertEqual(self.overflow(), 0)

    def test_a_new_routine_still_asks_for_the_folder(self):
        self.open("#/projects/1")
        self.page.locator("#project-more-toggle").click()
        self.page.get_by_role("tab", name="Routines").click()
        self.page.locator("#project-routine-add").click()
        field = self.page.locator("#routine-editor").get_by_label("Project folder")
        expect(field).to_be_visible()
        expect(field).to_be_editable()
        expect(field).to_have_value(self.workspace)

    def test_project_workflow_start_has_no_workspace_field(self):
        wf = {"id": "wf1", "name": "Issue review", "revision": 1,
              "definition": {"version": 2, "steps": []}}
        self.desk["workflows"] = [wf]
        self.api_get["/api/workflows/wf1"] = (200, {"workflow": wf})
        self.open("#/projects/1/workflows")
        self.page.locator("#project-workflows").get_by_role("button", name="Start run").click()
        dialog = self.page.locator("#workflow-start")
        expect(dialog).to_contain_text("Project: W")
        expect(dialog.get_by_label("Workspace")).to_be_hidden()
        expect(dialog.get_by_label("Inputs")).to_be_visible()

    def test_workflow_start_from_the_workflows_page_keeps_the_workspace_field(self):
        wf = {"id": "wf1", "name": "Issue review", "revision": 1,
              "definition": {"version": 2, "steps": []}}
        self.desk["workflows"] = [wf]
        self.api_get["/api/workflows/wf1"] = (200, {"workflow": wf})
        self.open("#/workflows")
        self.page.get_by_role("button", name="Start run").click()
        field = self.page.locator("#workflow-start").get_by_label("Workspace")
        expect(field).to_be_visible()
        expect(field).to_be_editable()
