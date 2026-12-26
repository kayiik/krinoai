"""M6 Krino DOM tests: personal names, accent, Studio look and shell.

Reuses the Workbench harness from dom_workbench (real ui/ files in Chromium, stubbed /api).
"""
import itertools
import json
import re
from pathlib import Path
from urllib.parse import parse_qs, urlsplit
from playwright.sync_api import expect

from dom_workbench import STAMP, WorkbenchHarness, review

SWATCHES = ["#5b5bd6", "#7c3aed", "#2563eb", "#0ea5e9", "#0f9d8a", "#16a34a", "#d97706", "#ef5b2f", "#e11d48"]
WHITE = (255, 255, 255)


def channels(css):
    numbers = [float(n) for n in re.findall(r"-?\d+(?:\.\d+)?", css)]
    if css.startswith("color(srgb"):
        return tuple(n * 255 for n in numbers[:3])
    return tuple(numbers[:3])


def luminance(rgb):
    def lin(c):
        c /= 255
        return c / 12.92 if c <= 0.03928 else ((c + 0.055) / 1.055) ** 2.4
    r, g, b = (lin(c) for c in rgb)
    return 0.2126 * r + 0.7152 * g + 0.0722 * b


def contrast(a, b):
    hi, lo = sorted((luminance(a), luminance(b)), reverse=True)
    return (hi + 0.05) / (lo + 0.05)


class KrinoUiTests(WorkbenchHarness):
    first_assistant_session_id = "first-home-conversation"

    def stage_first_home_send(self):
        self.desk["assistant"]["session_id"] = None
        self.desk["sessions"].clear()
        self.page.clock.install()
        self.page.clock.pause_at(self.page.evaluate("new Date(Date.now()+1000).toISOString()"))
        self.open("#/assistant")
        ask = self.page.locator("#ask-input")
        ask.fill("Please ask @Ass")
        self.page.locator("#ask-input-mention-list [role=option]").click()
        original = ask.input_value()
        path = "/api/assistant/message"
        with self.page.expect_response("**" + path):
            self.page.locator("#ask-send").click()
        request = self.bodies[path]
        self.assertIsNone(request["session_id"])
        self.assertIn('agent:assistant "Assistant"', request["text"])
        receipt = self.pending_sends[request["request_id"]]
        target = receipt["session_id"]
        self.assertEqual(target, self.first_assistant_session_id)
        self.assertNotEqual(target, self.desk["assistant"]["agent_id"])
        self.desk["assistant"]["session_id"] = target
        self.desk["sessions"].append({"id": target, "agent_id": "assistant", "state": "idle"})
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        expect(self.page.locator("#sv-msg")).to_be_visible()
        return original, receipt

    def check_first_home_undo(self, reload):
        original_text, receipt = self.stage_first_home_send()
        if reload:
            self.page.reload()
        self.page.get_by_role("button", name="Undo", exact=True).click()
        self.page.clock.fast_forward(5100)
        expect(self.page.locator("#sv-msg")).to_be_visible()
        expect(self.page.locator("#sv-msg")).to_have_value(original_text)
        restored_reference_count = self.page.locator("[data-composer-refs='sv-msg'] [data-id='assistant']").count()
        self.assertEqual(restored_reference_count, 1)
        deliveries = [r for r in self.pending_sends.values() if r.get("delivery")]
        self.assertEqual(deliveries, [])
        self.assertEqual(receipt["status"], "cancelled")
        restored_key = "msg:" + receipt["session_id"]
        self.assertEqual(self.page.evaluate(
            "(key) => import('/ui/modules/core.js').then(m => m.getDraft(key))", restored_key), original_text)
        self.assertEqual(self.message_writes(), [("POST", "/api/assistant/message"),
                                                ("DELETE", "/api/message-intents/" + receipt["request_id"])])

    def message_writes(self):
        return [(method, path) for method, path in self.posts
                if path.endswith("/message") or path.startswith("/api/message-intents/")]

    def test_first_home_send_undo_restores_visible_composer(self):
        self.check_first_home_undo(reload=False)

    def test_reloaded_first_home_send_undo_restores_visible_composer(self):
        self.check_first_home_undo(reload=True)

    def test_first_home_lost_cancel_response_reconciles_target_after_reload(self):
        raw, receipt = self.stage_first_home_send()
        path = "/api/message-intents/" + receipt["request_id"]
        reads = []
        def status(route):
            if route.request.method == "GET":
                reads.append(route.request.url)
                if len(reads) <= 2:
                    route.fulfill(status=503, json={"error": {"code": "unreachable", "message": "Status unavailable"}})
                    return
            self.route(route)
        self.page.route("**" + path, status)
        self.page.evaluate("""() => { const fetch = window.fetch;
          window.fetch = async (...args) => { const res = await fetch(...args);
            if (args[1]?.method === 'DELETE') { await res.text(); throw new TypeError('Lost cancellation receipt'); }
            return res; }; }""")
        with self.page.expect_response(lambda r: r.url.endswith(path) and r.request.method == "GET", timeout=2500):
            self.page.get_by_role("button", name="Undo", exact=True).click()
        self.assertEqual(receipt["status"], "cancelled")
        record = self.page.evaluate("""() => JSON.parse(localStorage[
          Object.keys(localStorage).find(k => k.startsWith('krino.pending-message.'))])""")
        self.assertEqual(record.get("restoreTarget"), receipt["session_id"])
        expect(self.page.locator("#pending-sends").get_by_role("button", name="Copy text")).to_have_count(0)
        check = self.page.locator("#pending-sends").get_by_role("button", name="Check send status")
        expect(check).to_be_visible()
        with self.page.expect_response(lambda r: r.url.endswith(path) and r.status == 503):
            self.page.reload()
        expect(check).to_be_visible()
        expect(self.page.locator("#pending-sends").get_by_role("button", name="Retry send")).to_have_count(0)
        check.click()
        expect(self.page.locator("#sv-msg")).to_have_value(raw)
        expect(self.page.locator("[data-composer-refs='sv-msg'] [data-reference='agent:assistant']")).to_have_count(1)
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0)
        self.assertIsNone(self.page.evaluate("import('/ui/modules/core.js').then(m => m.getDraft('ask'))"))
        self.assertEqual(len(reads), 3)
        self.assertEqual(self.message_writes(), [("POST", "/api/assistant/message"), ("DELETE", path)])

    def test_first_home_lost_cancel_request_follows_pending_then_sent_status(self):
        _, receipt = self.stage_first_home_send()
        path = "/api/message-intents/" + receipt["request_id"]
        def status(route):
            if route.request.method == "DELETE":
                route.abort()
            else:
                self.route(route)
        self.page.route("**" + path, status)
        undo = self.page.get_by_role("button", name="Undo", exact=True)
        with self.page.expect_response(lambda r: r.url.endswith(path) and r.request.method == "GET", timeout=2500) as pending:
            undo.click()
        self.assertEqual(pending.value.json()["status"], "pending")
        expect(undo).to_be_visible()
        with self.page.expect_response("**" + path) as delivered:
            self.page.clock.fast_forward(5100)
        self.assertEqual(delivered.value.json()["status"], "sent")
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0)
        expect(self.page.locator("#sv-msg")).to_have_value("")
        self.assertEqual(self.message_writes(), [("POST", "/api/assistant/message")])

    def test_competing_first_home_send_keeps_a_scoped_copy_not_a_draft(self):
        self.check_competing_first_home(lost=False)

    def test_lost_first_home_response_keeps_a_copy_without_a_destination(self):
        self.check_competing_first_home(lost=True)

    def check_competing_first_home(self, lost):
        self.desk["assistant"]["session_id"] = None
        self.desk["sessions"].clear()
        self.open("#/assistant")
        winner = self.context.new_page()
        winner.route("**/*", self.route)
        winner.goto(self.page.url)
        ask = self.page.locator("#ask-input")
        ask.fill("First line\nLosing tab @Ass")
        self.page.locator("#ask-input-mention-list [data-id=assistant]").click()
        raw = ask.input_value()
        held = []
        self.page.route("**/api/assistant/message", lambda route: held.append(route))
        if lost:
            self.page.evaluate("""() => { const fetch = window.fetch;
              window.fetch = async (...args) => { const r = await fetch(...args);
                if (args[0] === '/api/assistant/message') { await r.text(); throw new TypeError('Response lost'); }
                return r; }; }""")
        with self.page.expect_request("**/api/assistant/message"):
            self.page.locator("#ask-send").click()
        winner.locator("#ask-input").fill("Winning tab")
        winner.locator("#ask-send").click()
        expect(winner.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        target = next(iter(self.pending_sends.values()))["session_id"]
        self.desk["assistant"]["session_id"] = target
        self.desk["sessions"].append({"id": target, "agent_id": "assistant", "state": "idle"})
        held[0].fulfill(status=409, json={"error": {"code": "CONVERSATION_CHANGED",
            "message": "The current conversation changed.", "current_session_id": target}})
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        expect(ask).to_be_hidden()
        box = self.page.locator("#pending-sends")
        action = box.get_by_role("button", name="Copy text", exact=True)
        expect(action).to_be_visible()
        self.page.reload()
        expect(action).to_be_visible()
        expect(box.get_by_role("button", name="Retry send")).to_have_count(0)
        expect(box.get_by_role("button", name="Put back in the message box")).to_have_count(0)
        link = box.get_by_role("link", name="Open conversation", exact=True)
        if lost:
            expect(link).to_have_count(0)
            expect(box).not_to_contain_text("was not sent")
        else:
            expect(link).to_have_attribute("href", "#/session/" + target)
        self.page.evaluate("""Object.defineProperty(navigator, 'clipboard', {value: {
          writeText: async text => { window.copied = text; }}})""")
        action.click()
        copied = self.page.evaluate("window.copied")
        self.assertIn(raw, copied)
        self.assertIn('agent:assistant "Assistant"', copied)
        self.assertEqual(self.page.evaluate("Object.keys(localStorage).filter(k => k.startsWith('krino.message-draft.'))"), [])
        if not lost:
            link.click()
        expect(self.page.locator("#sv-msg")).to_have_value("")
        self.assertEqual(len(held), 1)
        self.assertEqual([p for _, p in self.posts if p.endswith("/message")], ["/api/assistant/message"])
        self.page.evaluate("location.hash='token=another-operator'")
        expect(box.get_by_role("button", name="Copy text")).to_have_count(0)
        expect(self.page.locator("body")).not_to_contain_text("Losing tab")

    def test_first_home_undo_after_rotation_restores_only_the_receipt_target(self):
        original_text, receipt = self.stage_first_home_send()
        target = receipt["session_id"]
        self.desk["assistant"].update(session_id="replacement", history=[{"session_id": target, "created_at": STAMP}])
        self.desk["sessions"].append({"id": "replacement", "agent_id": "assistant", "state": "idle"})
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        self.page.locator("#sv-msg").fill("Replacement draft")
        self.page.get_by_role("button", name="Undo", exact=True).click()
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0)
        expect(self.page.locator("#sv-msg")).to_have_value("Replacement draft")
        self.page.evaluate("(id) => location.hash='#/session/'+id", target)
        expect(self.page.locator("#sv-msg")).to_have_value(original_text)

    def test_first_home_cancel_response_after_connection_switch_does_not_restore(self):
        _, receipt = self.stage_first_home_send()
        held = []
        self.page.route("**/api/message-intents/*", lambda route: held.append(route))
        with self.page.expect_request(lambda r: r.method == "DELETE"):
            self.page.get_by_role("button", name="Undo", exact=True).click()
        self.page.evaluate("location.hash='token=another-operator'")
        expect(self.page.locator("#toasts")).to_contain_text("another connection")
        self.page.evaluate("location.hash='#/assistant'")
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        self.page.locator("#sv-msg").fill("Other operator's draft")
        with self.page.expect_response("**/api/message-intents/*") as response:
            self.route(held.pop())
        response.value.finished()
        expect(self.page.locator("#sv-msg")).to_have_value("Other operator's draft")
        expect(self.page.locator("[data-composer-refs='sv-msg'] [data-id='assistant']")).to_have_count(0)
        self.assertEqual(receipt["status"], "cancelled")

    def test_historical_assistant_undo_never_restores_into_current_home(self):
        self.desk["assistant"]["history"] = [{"session_id": "old", "created_at": STAMP}]
        self.desk["sessions"].append({"id": "old", "agent_id": "assistant", "state": "idle"})
        self.open("#/session/old")
        self.page.locator("#sv-msg").fill("Earlier conversation only")
        with self.page.expect_response("**/api/sessions/old/message"):
            self.page.locator("#sv-send").click()
        self.page.evaluate("location.hash='#/assistant'")
        self.page.locator("#sv-msg").fill("Current conversation only")
        self.page.get_by_role("button", name="Undo", exact=True).click()
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0)
        expect(self.page.locator("#sv-msg")).to_have_value("Current conversation only")
        self.page.evaluate("location.hash='#/session/old'")
        expect(self.page.locator("#sv-msg")).to_have_value("Earlier conversation only")

    def test_shell_uses_personal_names(self):
        self.desk["settings"].update(product_name="Atlas Desk", home_name="Bridge")
        self.open()
        expect(self.page.locator(".brand-name")).to_have_text("Atlas Desk")
        expect(self.page).to_have_title(re.compile("Atlas Desk"))
        self.assertIn("Bridge", self.page.locator("#rail a.rail-link").first.inner_text())
        self.assertNotIn("Krino", self.page.title())

    def test_static_app_copy_follows_the_product_name(self):
        self.desk["settings"].update(product_name="Atlas Desk")
        self.open()
        texts = self.page.evaluate("() => [...document.querySelectorAll('[data-product]')].map((n) => n.textContent)")
        self.assertGreaterEqual(len(texts), 5)
        self.assertEqual(set(texts), {"Atlas Desk"})
        self.assertEqual(self.page.evaluate("() => document.body.textContent.includes('Krino loads them')"), False)

    def test_personal_names_render_as_text(self):
        hostile = "<img src=x onerror=alert(1)>"
        self.desk["settings"].update(product_name=hostile, home_name=hostile, assistant_name=hostile)
        self.open()
        expect(self.page.locator(".brand-name")).to_have_text(hostile)
        self.assertIn(hostile, self.page.locator("#rail a.rail-link").first.inner_text())
        self.assertEqual(self.page.locator("img").count(), 0)
        self.assertIn(hostile, self.page.title())

    def test_every_accent_keeps_aa_contrast(self):
        self.open()
        self.page.add_style_tag(content="*{transition:none!important}")
        for accent in SWATCHES:
            with self.subTest(accent=accent):
                self.desk["settings"]["accent"] = accent
                self.page.evaluate("import('/ui/modules/core.js').then((m) => m.poll())")
                expect(self.page.locator("#btn-new")).to_have_css("background-color", re.compile(r"rgb"))
                self.page.wait_for_function(
                    "(a) => getComputedStyle(document.documentElement).getPropertyValue('--accent').trim() === a", arg=accent)
                button = self.page.evaluate(
                    "() => { const s = getComputedStyle(document.querySelector('#btn-new'));"
                    " return [s.color, s.backgroundColor]; }")
                self.assertGreaterEqual(contrast(channels(button[0]), channels(button[1])), 4.5)
                text = self.page.evaluate(
                    "() => { const p = document.createElement('span'); p.style.color = 'var(--accent-text)';"
                    " document.body.append(p); const c = getComputedStyle(p).color; p.remove(); return c; }")
                self.assertGreaterEqual(contrast(channels(text), WHITE), 4.5)
                soft = self.page.evaluate(
                    "() => { const p = document.createElement('span'); p.className = 'badge badge-accent'; p.textContent = 'x';"
                    " document.body.append(p); const s = getComputedStyle(p);"
                    " const r = [s.color, s.backgroundColor]; p.remove(); return r; }")
                self.assertNotIn("/", soft[1])
                self.assertGreaterEqual(contrast(channels(soft[0]), channels(soft[1])), 4.5)

    def test_accent_text_uses_66_percent_floor_when_white_contrast_is_low(self):
        self.open()
        value = self.page.evaluate(
            "() => import('/ui/modules/core.js').then((m) => {"
            " m.applyAccent('#0f9d8a');"
            " return getComputedStyle(document.documentElement).getPropertyValue('--accent-text').trim();"
            "})")
        self.assertRegex(value, r"66%")

    def test_primary_button_hover_keeps_aa_contrast_for_every_accent(self):
        self.open()
        self.page.add_style_tag(content="*{transition:none!important}")
        for accent in SWATCHES:
            with self.subTest(accent=accent):
                self.desk["settings"]["accent"] = accent
                self.page.evaluate("import('/ui/modules/core.js').then((m) => m.poll())")
                self.page.wait_for_function(
                   "(a) => getComputedStyle(document.documentElement).getPropertyValue('--accent').trim() === a", arg=accent)
                self.page.locator("#btn-new").hover()
                found = self.page.evaluate(
                   "() => { const e = document.querySelector('#btn-new'); const s = getComputedStyle(e);"
                   " return [s.color, s.backgroundColor, s.opacity, s.filter, e.matches(':hover')]; }")
                self.assertTrue(found[4])
                self.assertEqual((found[2], found[3]), ("1", "none"))
                self.assertNotIn("/", found[1])
                self.assertGreaterEqual(contrast(channels(found[0]), channels(found[1])), 4.5)

    def test_control_borders_and_focus_stay_visible_with_light_accents(self):
        self.desk["settings"]["accent"] = "#0ea5e9"
        self.open()
        self.page.wait_for_function(
            "() => getComputedStyle(document.documentElement).getPropertyValue('--accent').trim() === '#0ea5e9'")
        border = self.page.evaluate("() => getComputedStyle(document.querySelector('#btn-jump')).borderTopColor")
        self.assertGreaterEqual(contrast(channels(border), WHITE), 3.0)
        self.page.locator("#btn-jump").focus()
        ring = self.page.evaluate("() => getComputedStyle(document.querySelector('#btn-jump')).boxShadow")
        ring_color = re.findall(r"rgb\([^)]*\)", ring)[-1]
        self.assertGreaterEqual(contrast(channels(ring_color), WHITE), 3.0)

    def test_unoffered_accent_uses_the_default(self):
        self.desk["settings"]["accent"] = "#000001"
        self.open()
        self.assertEqual(self.page.evaluate("getComputedStyle(document.documentElement).getPropertyValue('--accent').trim()"),SWATCHES[0])

    def test_playground_tokens_and_defaults(self):
        self.desk["settings"] = {}
        self.open()
        tokens = self.page.evaluate(
            "() => { const s = getComputedStyle(document.documentElement);"
            " return Object.fromEntries(['--bg','--surface','--surface-2','--border','--divider','--fg','--fg2','--muted','--accent',"
            "'--good','--warn','--bad','--info','--radius','--btn-radius'].map((k) => [k, s.getPropertyValue(k).trim()])); }")
        self.assertEqual(tokens["--bg"], "#f7f8fc")
        self.assertEqual(tokens["--surface-2"], "#f1f3f9")
        self.assertEqual((tokens["--border"], tokens["--divider"]), ("#dfe3ed", "#eff0f3"))
        self.assertEqual((tokens["--fg"], tokens["--fg2"], tokens["--muted"]), ("#171c2e", "#394057", "#656e82"))
        self.assertEqual((tokens["--good"], tokens["--warn"], tokens["--bad"], tokens["--info"]),
                         ("#12805c", "#b45309", "#c0362c", "#3b5bdb"))
        self.assertEqual((tokens["--radius"], tokens["--btn-radius"]), ("17px", "10px"))
        self.assertEqual(tokens["--accent"], "#5b5bd6")
        expect(self.page.locator(".brand-name")).to_have_text("Krino")
        self.assertIn("Home", self.page.locator("#rail a.rail-link").first.inner_text())

    def test_names_default_and_technical_details_follow_the_preference(self):
        self.desk["settings"] = {"operator": "  "}
        self.open()
        found = self.page.evaluate(
            "import('/ui/modules/core.js').then((m) => m.names())")
        self.assertEqual(found, {"product": "Krino", "home": "Home", "assistant": "Assistant", "operator": "the operator"})
        shut = "import('/ui/modules/core.js').then((m) => m.technicalDetails('Technical details', ['x']).open)"
        self.assertFalse(self.page.evaluate(shut))
        self.page.evaluate("localStorage.setItem('krino.technicalOpen', '1')")
        self.assertTrue(self.page.evaluate(shut))
        self.assertEqual(self.page.evaluate(
            "import('/ui/modules/core.js').then((m) => m.technicalDetails('T', ['x']).hasAttribute('data-technical'))"), True)

    def test_rail_has_settings_and_glossary_after_destinations(self):
        self.open()
        labels = [text.strip() for text in self.page.locator("#rail a.rail-link").all_inner_texts()]
        self.assertEqual([re.sub(r"\d+$", "", t).strip() for t in labels],
                         ["Home", "Assistant", "Missions", "Inbox", "Agents", "Workflows", "Projects", "Connections", "Add-ons", "Settings", "Glossary"])
        expect(self.page.locator("#rail a.rail-link").last).to_have_attribute("href", "#/glossary")

    def test_no_horizontal_overflow_at_1440_and_390(self):
        for size in ({"width": 1440, "height": 900}, {"width": 390, "height": 844}):
            self.page.set_viewport_size(size)
            for fragment in ("#/", "#/inbox", "#/missions", "#/agents", "#/workflows", "#/settings"):
                with self.subTest(size=size["width"], fragment=fragment):
                    self.open(fragment)
                    self.assertLessEqual(self.overflow(), 0)


def card_fixtures():
    gate = {"kind": "workflow_gate", "run_id": "r1", "workflow_id": "wf1", "step_key": "review", "attempt": 1,
            "decision_id": "d1", "prompt": "Ship?", "send_back_targets": ["build", "spec"], "upstream": [],
            "routes": {"small": ["a"], "large": ["b"]}}
    return {
        "questions": {"kind": "questions", "set_id": "s1", "round": 1, "title": "Pick", "session_id": "asst",
                      "questions": [{"id": "a", "headline": "Which one?", "choices": [{"id": "x", "label": "X"}]}]},
        "settled": {"kind": "settled", "set_id": "s2", "title": "Ship it", "summary": "Plan", "brief": "Do it",
                    "session_id": "asst", "task_id": 7},
        "gate": gate,
        "review": review(8),
        "approval": {"kind": "approval", "approval_id": "ap1", "decision_id": "dap", "scope_kind": "dir_access",
                     "target": "C:\\work", "reason": "Needs the folder", "agent_id": "assistant", "task_id": 7,
                     "workspace_id": 1},
        "attention": {"kind": "attention", "session_id": "asst", "message": "Look at this", "url": "https://example.com/x", "attention_generation": "attention-gen-1"},
        "stalled": {"kind": "stalled", "session_id": "asst", "reason": "failed", "detail": "It failed"},
        "blocked": {"kind": "blocked_mission", "task_id": 7, "code": "T-7", "title": "Seven", "reason": "No folder",
                    "session_id": "asst"},
        "routine": {"kind": "routine_paused", "routine_id": 1, "revision": 2, "failures": 3, "reason": "Too many failures"},
        "message_budget": {"kind": "message_budget", "session_id": "asst", "scope": "s", "decision_id": "dm", "used": 10,
                           "limit": 10, "message_count": 0, "messages": []},
        "watch_budget": {"kind": "watch_budget", "session_id": "asst", "decision_id": "dw", "detail": "Paused",
                         "limit": 10, "skipped": 2},
    }


DECISIONS = {
    "questions": ["Send answers"],
    "settled": ["Start implementation", "Send back…"],
    "gate": ["Accept", "Send back…", "Stop run"],
    "review": ["Accept", "Send back…"],
    "approval": ["Approve", "Deny…"],
    "attention": ["Reply…", "Open link: example.com", "Dismiss"],
    "stalled": ["Resume", "Send back…", "Stop"],
    "blocked": ["Fix and resume…", "Send back…", "Cancel mission"],
    "routine": ["Resume"],
}
ROLES = ["primary", "secondary", "destructive"]
SHOWS = itertools.count(1)


class InboxDecisionTests(WorkbenchHarness):
    def show(self, *names, **changes):
        cards = card_fixtures()
        for name, change in changes.items():
            cards[name].update(change)
        self.desk.pop("grouped_needs", None)
        self.desk["needs_you"] = [cards[name] for name in names]
        self.desk["routines"] = [{"id": 1, "name": "Nightly", "revision": 2, "enabled": False}]
        self.page.goto(f"https://krino.test/?show={next(SHOWS)}#/inbox")
        expect(self.page.locator("#conn")).to_contain_text("Live")

    def test_every_card_has_at_most_three_decision_buttons_in_fixed_positions(self):
        for name, labels in DECISIONS.items():
            with self.subTest(kind=name):
                self.show(name)
                buttons = self.page.locator("#needs-list [data-decision]")
                self.assertEqual([t.strip() for t in buttons.all_inner_texts()], labels)
                roles = buttons.evaluate_all("(els) => els.map((e) => e.dataset.decision)")
                self.assertLessEqual(len(roles), 3)
                self.assertEqual(roles, [r for r in ROLES if r in roles])
                self.assertEqual(roles[0], "primary")
                if len(labels) > 1 and labels[1] == "Send back…":
                    self.assertEqual(roles[1], "secondary")
                boxes = buttons.evaluate_all("(els) => els.map((e) => e.getBoundingClientRect().left)")
                self.assertEqual(boxes, sorted(boxes))
                if "destructive" in roles:
                    self.assertEqual(roles[-1], "destructive")

    def test_extra_actions_sit_under_more_and_are_not_decision_buttons(self):
        self.show("review")
        more = self.page.locator("#needs-list .need-more")
        expect(more).to_have_count(1)
        expect(more.locator("summary")).to_have_text("More")
        expect(more.locator("[data-decision]")).to_have_count(0)
        more.locator("summary").click()
        for label in ("Give it to another agent…", "Cancel mission…"):
            expect(more.get_by_role("button", name=label)).to_have_count(1)

    def test_gate_card_lists_routes_and_posts_chosen_route(self):
        self.show("gate", gate={"routes": {"small": ["write"], "large": ["design", "review"]}})
        gate = self.page.locator("#needs-list .need-workflow-gate")
        accept = gate.get_by_role("button", name="Accept", exact=True)
        expect(gate.get_by_role("radio")).to_have_count(2)
        expect(gate.get_by_role("radio", name="small → write", exact=True)).to_be_visible()
        expect(gate.get_by_role("radio", name="large → design, review", exact=True)).to_be_visible()
        expect(gate.get_by_text("Choose how to continue", exact=True)).to_be_visible()
        expect(gate.get_by_role("link", name="Open workflow run")).to_have_attribute("href", "#/workflow-run/r1")
        expect(accept).to_be_disabled()
        gate.get_by_label("small").check()
        expect(accept).to_be_enabled()
        accept.click()
        expect(gate).to_contain_text("Decision recorded")
        self.assertEqual(self.bodies["/api/workflow-runs/r1/gates/review"],
                         {"action": "approve", "route": "small", "decision_id": "d1"})

    def test_gate_card_without_routes_posts_no_route(self):
        gate = card_fixtures()["gate"]
        del gate["routes"]
        self.desk.pop("grouped_needs", None)
        self.desk["needs_you"] = [gate]
        self.open("#/inbox")
        card = self.page.locator("#needs-list .need-workflow-gate")
        expect(card.get_by_role("radio")).to_have_count(0)
        card.get_by_role("button", name="Accept", exact=True).click()
        expect(card).to_contain_text("Decision recorded")
        self.assertEqual(self.bodies["/api/workflow-runs/r1/gates/review"], {"decision_id": "d1", "action": "approve"})

    def test_gate_default_route_is_preselected_and_sends_no_route_until_another_is_chosen(self):
        self.show("gate", gate={"default_route": ["a"]})
        card = self.page.locator("#needs-list .need-workflow-gate")
        expect(card.get_by_role("radio", checked=True)).to_have_count(1)
        card.get_by_role("button", name="Accept", exact=True).click()
        self.assertEqual(self.bodies["/api/workflow-runs/r1/gates/review"], {"decision_id": "d1", "action": "approve"})

    def test_gate_route_and_note_stay_with_their_own_decision(self):
        self.show("gate")
        card = self.page.locator("#needs-list .need-workflow-gate")
        card.get_by_label("large").check()
        card.get_by_label("Feedback note").fill("go big")
        self.page.evaluate("() => document.activeElement.blur()")
        self.desk["needs_you"] = [{**card_fixtures()["gate"], "decision_id": "d2"}]
        self.page.evaluate("async () => { window.__core = await import('/ui/modules/core.js'); __core.pollSoon(); }")
        self.page.wait_for_function("() => __core.desk().needs_you?.[0]?.decision_id === 'd2'")
        expect(card.get_by_role("radio", checked=True)).to_have_count(0)
        expect(card.get_by_role("button", name="Accept", exact=True)).to_be_disabled()
        expect(card.get_by_label("Feedback note")).to_have_value("")

    def test_gate_stop_and_send_back_open_inline_forms(self):
        self.show("gate")
        card = self.page.locator("#needs-list .need-workflow-gate")
        card.get_by_role("button", name="Stop run", exact=True).click()
        card.get_by_role("button", name="Confirm stop", exact=True).click()
        expect(card).to_contain_text("Decision recorded")
        self.assertEqual(self.bodies["/api/workflow-runs/r1/gates/review"], {"decision_id": "d1", "action": "stop"})

    def test_filters_show_matching_kinds(self):
        cards = card_fixtures()
        self.desk.pop("grouped_needs", None)
        self.desk["needs_you"] = [cards[n] for n in ("questions", "settled", "gate", "review", "approval", "attention",
                                                     "stalled", "blocked")]
        self.desk["routines"] = []
        self.open("#/inbox")
        chips = self.page.locator("#needs-filters button")
        self.assertEqual([t.strip() for t in chips.all_inner_texts()], ["All", "Questions", "Decisions", "Access", "Problems"])
        shown = lambda: sorted(self.page.locator("#needs-list > article").evaluate_all(
            "(els) => els.map((e) => [...e.classList].find((c) => c.startsWith('need-') && c !== 'need-group'))"))
        expect(self.page.locator("#needs-list > article")).to_have_count(8)
        for label, kinds in (("Questions", ["need-questions"]),
                             ("Decisions", ["need-review", "need-settled", "need-workflow-gate"]),
                             ("Access", ["need-approval"]),
                             ("Problems", ["need-blocked-mission", "need-stalled"])):
            with self.subTest(filter=label):
                chips.filter(has_text=label).click()
                expect(self.page.locator("#needs-list > article")).to_have_count(len(kinds))
                self.assertEqual(shown(), sorted(kinds))
                expect(chips.filter(has_text=label)).to_have_attribute("aria-pressed", "true")
        chips.filter(has_text="All").click()
        expect(self.page.locator("#needs-list > article")).to_have_count(8)

    def test_limits_are_folded_and_offer_allow_10_more(self):
        self.show("review", "message_budget", "watch_budget")
        limits = self.page.locator("#sec-limits")
        expect(limits).to_be_visible()
        self.assertFalse(limits.evaluate("(el) => el.open"))
        expect(self.page.locator("#needs-list .need-message-budget, #needs-list .need-watch-budget")).to_have_count(0)
        expect(limits.locator("#limits-title")).to_contain_text("Limits")
        limits.locator("#limits-title").click()
        budget = limits.locator(".need-message-budget")
        expect(budget.get_by_role("button", name="Allow 10 more", exact=True)).to_be_visible()
        expect(budget.get_by_role("button", name="Keep paused", exact=True)).to_be_visible()
        self.assertEqual(budget.get_by_role("button").all_inner_texts()[:2], ["Allow 10 more", "Keep paused"])
        expect(limits.locator(".need-watch-budget").get_by_role("button", name="Allow 10 more", exact=True)).to_be_visible()
        budget.get_by_role("button", name="Allow 10 more", exact=True).click()
        expect(budget).to_contain_text("Ten more message wakes allowed.")
        self.assertEqual(self.bodies["/api/sessions/asst/message-wakes"],
                         {"action": "allow", "scope": "s", "decision_id": "dm"})

    def test_limits_section_is_absent_when_nothing_is_paused(self):
        self.show("review")
        expect(self.page.locator("#sec-limits")).to_be_hidden()

    def test_access_card_hides_flag_text_until_technical_details_open(self):
        self.show("approval")
        card = self.page.locator("#needs-list .need-approval")
        technical = card.locator("[data-technical]")
        expect(technical).to_have_count(1)
        self.assertIn("--add-dir", technical.text_content())
        self.assertNotIn("--add-dir", card.inner_text())
        self.assertFalse(technical.evaluate("(el) => el.open"))
        expect(card).to_contain_text("C:\\work")
        technical.locator("summary").click()
        expect(technical).to_contain_text("--add-dir")

    def test_access_card_offers_allow_for_and_inline_deny(self):
        self.show("approval")
        card = self.page.locator("#needs-list .need-approval")
        self.assertEqual(card.get_by_label("Allow for").locator("option").all_text_contents(),
                         ["This turn", "1 hour", "This mission", "Always in this project"])
        card.get_by_label("Allow for").select_option("mission")
        card.get_by_role("button", name="Approve", exact=True).click()
        expect(card).to_contain_text("Decision recorded")
        self.assertEqual(self.bodies["/api/approvals/ap1/decision"],
                         {"decision_id": "dap", "action": "approve", "duration": "mission"})

    def test_access_deny_needs_its_inline_form(self):
        self.show("approval")
        card = self.page.locator("#needs-list .need-approval")
        card.get_by_role("button", name="Deny…", exact=True).click()
        card.get_by_label("Denial note").fill("Use the assigned folder")
        card.get_by_role("button", name="Deny", exact=True).click()
        expect(card).to_contain_text("Decision recorded")
        self.assertEqual(self.bodies["/api/approvals/ap1/decision"],
                         {"decision_id": "dap", "action": "deny", "note": "Use the assigned folder"})

    def test_questions_send_waits_for_every_answer_mode_and_names_the_agent_in_publish(self):
        self.show("questions")
        card = self.page.locator("#needs-list .need-questions")
        send = card.get_by_role("button", name="Send answers", exact=True)
        expect(send).to_be_disabled()
        expect(card.get_by_label("Let Assistant publish (push, open a PR) in its next turn")).to_have_count(1)
        card.locator("label.choice").click()
        expect(send).to_be_enabled()

    def review_send_back(self, target):
        self.api_post["/api/tasks/8/action"] = {"task": {"id":8,"status":"active"}, "follow_up": target}
        self.show("review")
        card = self.page.locator("#needs-list .need-review")
        card.get_by_role("button", name="Send back…", exact=True).click()
        card.get_by_label("What should change?").fill("Add tests")
        card.get_by_role("button", name="Send back", exact=True).click()
        self.page.wait_for_timeout(200)
        self.assertEqual([p for p in self.posts if p[1] == "/api/tasks/8/action"], [("POST", "/api/tasks/8/action")])
        self.assertEqual(self.bodies["/api/tasks/8/action"], {"action": "follow_up", "text": "Add tests"})
        return card

    def test_send_back_opens_inline_for_a_review(self):
        card = self.review_send_back({"kind":"owner","session_id":"asst","task_id":8})
        expect(card).to_contain_text("Sent back to the agent")
        expect(self.page.locator("#toasts")).to_contain_text("Sent back to the agent")

    def test_review_send_back_that_starts_a_separate_mission_says_so(self):
        card = self.review_send_back({"kind":"separate","task_id":10})
        expect(card).to_contain_text("separate follow-up mission was started")
        expect(card).not_to_contain_text("Sent back to the agent")
        expect(self.page.locator("#toasts")).to_contain_text("separate follow-up mission was started")
        expect(self.page.locator("#toasts")).not_to_contain_text("Sent back to the agent")

    def test_review_send_back_without_a_proven_outcome_only_says_the_note_was_sent(self):
        card = self.review_send_back(None)
        expect(card).to_contain_text("Your note was sent")
        expect(card).not_to_contain_text("Sent back to the agent")
        expect(self.page.locator("#toasts")).not_to_contain_text("Sent back to the agent")

    def test_long_authored_targets_are_kept_whole_and_do_not_overflow(self):
        target = "POST /api/projects\nCanonical:\n" + "C:\\very_long_folder_name\\" * 20 + "last_piece"
        self.show("approval", approval={"target": target})
        card = self.page.locator("#needs-list .need-approval")
        self.assertIn(target, card.inner_text())
        for size in ({"width": 1440, "height": 900}, {"width": 390, "height": 844}):
            self.page.set_viewport_size(size)
            self.assertLessEqual(self.overflow(), 0)

    def settle(self):
        self.page.wait_for_function(
            "() => document.getAnimations().every((a) => a.playState !== 'running' && a.playState !== 'pending')")

    CONTROL = """(el) => {
        const parse = (c) => { const v = c.match(/[\\d.]+/g).map(Number);
            return c.startsWith('color(srgb') ? v.map((x, i) => (i < 3 ? x * 255 : x)) : v; };
        const lum = ([r, g, b]) => [r, g, b].map((v) => { v /= 255;
            return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4; })
            .reduce((s, v, i) => s + v * [0.2126, 0.7152, 0.0722][i], 0);
        const ratio = (a, b) => { const [hi, lo] = [lum(a), lum(b)].sort((x, y) => y - x); return (hi + 0.05) / (lo + 0.05); };
        const under = (node) => { let bg = [255, 255, 255];
            const chain = []; for (let n = node; n; n = n.parentElement) chain.unshift(getComputedStyle(n).backgroundColor);
            for (const c of chain) { const p = parse(c); const a = p.length > 3 ? p[3] : 1;
                if (a > 0) bg = [0, 1, 2].map((i) => p[i] * a + bg[i] * (1 - a)); }
            return bg; };
        const style = getComputedStyle(el);
        const around = under(el.parentElement);
        const own = under(el);
        const fg = parse(style.color).slice(0, 3);
        const border = parse(style.borderTopColor).slice(0, 3);
        const edge = Math.max(parseFloat(style.borderTopWidth) > 0 ? ratio(border, around) : 1, ratio(own, around));
        return { text: ratio(fg, own), edge };
    }"""

    def check_controls(self, locator, label, boundary=True):
        for i in range(locator.count()):
            control = locator.nth(i)
            if not control.is_visible() or control.is_disabled():
                continue
            self.settle()
            measured = control.evaluate(self.CONTROL)
            name = f"{label} '{control.inner_text() or control.get_attribute('aria-label')}' {measured}"
            self.assertGreaterEqual(measured["text"], 4.5, name)
            if boundary:
                self.assertGreaterEqual(measured["edge"], 3, name)

    def test_open_more_menus_forms_and_filters_fit_and_stay_legible(self):
        names = ("review", "stalled", "blocked", "attention", "settled")
        for size in ({"width": 1440, "height": 900}, {"width": 390, "height": 844}):
            with self.subTest(width=size["width"]):
                self.page.set_viewport_size(size)
                self.show(*names)
                for form in self.page.locator("#needs-list [data-decision]:has-text('Send back…')").all():
                    form.click()
                for summary in self.page.locator("#needs-list .need-more > summary").all():
                    summary.click()
                self.assertGreater(self.page.locator("#needs-list .need-more[open]").count(), 0)
                self.assertGreater(self.page.locator("#needs-list .inline-form").count(), 0)
                self.assertLessEqual(self.overflow(), 0)
                for menu in self.page.locator("#needs-list .need-more[open] .more-list").all():
                    box = menu.bounding_box()
                    self.assertGreaterEqual(box["x"], 0)
                    self.assertLessEqual(box["x"] + box["width"], size["width"])
                    for item in menu.locator(".btn").all():
                        inner = item.bounding_box()
                        self.assertGreaterEqual(inner["x"], 0)
                        self.assertLessEqual(inner["x"] + inner["width"], size["width"])
                for scope in ("#needs-list .more-list .btn", "#needs-list .need-more > summary",
                              "#needs-list .decision-row > .btn", "#needs-list .inline-form button",
                              "#needs-list .inline-form textarea", "#needs-filters button"):
                    self.check_controls(self.page.locator(scope), scope)
                chips = self.page.locator("#needs-filters button")
                chips.filter(has_text="Decisions").click()
                self.check_controls(chips, "pressed chips")

    def test_os_dark_preference_does_not_introduce_a_dark_look(self):
        self.page.emulate_media(color_scheme="dark")
        self.show("review", "stalled")
        self.page.locator("#needs-list .need-more > summary").first.click()
        look = self.page.evaluate("""() => {
            const bg = (sel) => getComputedStyle(document.querySelector(sel)).backgroundColor;
            return [getComputedStyle(document.documentElement).colorScheme, bg('body'), bg('#needs-list .need-review'),
                    bg('#needs-list .more-list')];
        }""")
        self.assertEqual(look[0], "light")
        self.assertEqual(look[1:], ["rgb(247, 248, 252)", "rgb(255, 255, 255)", "rgb(255, 255, 255)"])

    def test_gate_and_result_cards_carry_the_table_kind_tags(self):
        self.show("gate", "review")
        kinds = self.page.locator("#needs-list .need-kind").all_inner_texts()
        self.assertEqual(sorted(t.strip() for t in kinds), ["GATE", "RESULT"])
        for card, tag in (("need-workflow-gate", "Gate"), ("need-review", "Result")):
            self.assertEqual(self.page.locator(f"#needs-list .{card} .need-kind").evaluate("(e) => e.textContent"), tag)

    def test_attention_stays_actionable_after_reply_and_for_a_later_request(self):
        self.page.clock.install()
        self.show("attention")
        card = self.page.locator("#needs-list .need-attention")
        card.get_by_role("button", name="Reply…", exact=True).click()
        card.get_by_label("Your reply").fill("On it")
        card.get_by_role("button", name="Send reply", exact=True).click()
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        expect(card.get_by_label("Your reply")).to_have_value("On it")
        self.page.clock.fast_forward(5100)
        expect(card.locator(".sent-note")).to_have_text("Sent. The agent picks it up with its next tool call.")
        expect(card.get_by_label("Your reply")).to_have_count(0)
        receipt, = self.pending_sends.values()
        self.assertEqual((receipt["session_id"], receipt["delivery"]), ("asst", "next_tool_result"))
        for label in ("Reply…", "Dismiss"):
            expect(card.get_by_role("button", name=label, exact=True)).to_be_visible()
        card.get_by_role("button", name="Dismiss", exact=True).click()
        self.assertIn("/api/sessions/asst/clear-attention", self.bodies)
        self.desk["needs_you"] = [{**card_fixtures()["attention"], "message": "A different question"}]
        self.page.evaluate("async () => { window.__core = await import('/ui/modules/core.js'); __core.pollSoon(); }")
        expect(card).to_contain_text("A different question")
        expect(card.locator(".sent-note")).to_have_count(0)
        for label in ("Reply…", "Dismiss"):
            expect(card.get_by_role("button", name=label, exact=True)).to_be_enabled()
        re_raised = {**card_fixtures()["attention"], "attention_generation": "attention-gen-2"}
        self.desk["needs_you"] = [re_raised]
        self.page.evaluate("async () => { window.__core = await import('/ui/modules/core.js'); __core.pollSoon(); }")
        expect(card).to_contain_text("Look at this")
        expect(card.locator(".sent-note")).to_have_count(0)

    def test_watch_limit_card_names_the_choices_and_keep_paused_leaves_it_visible(self):
        self.show("watch_budget", watch_budget={"detail": "Watch wakes reached their hourly wake budget. Acknowledge to allow another bounded batch."})
        self.page.locator("#limits-title").click()
        card = self.page.locator("#limits-list .need-watch-budget")
        text = card.inner_text()
        for old in ("Acknowledge", "transitions", "wake budget"):
            self.assertNotIn(old, card.evaluate("(el) => { const c = el.cloneNode(true); c.querySelectorAll('[data-technical]').forEach((n) => n.remove()); return c.textContent; }"))
        self.assertIn("rolling hour", text)
        self.assertIn("further matching change", text)
        self.assertIn("2 skipped", text)
        self.assertIn("Allow 10 more", text)
        card.get_by_role("button", name="Keep paused", exact=True).click()
        self.assertNotIn("/api/watches/budget/acknowledge", self.bodies)
        expect(card).to_contain_text("Kept paused")
        expect(card).to_contain_text("rolling hour")
        expect(self.page.locator("#limits-title")).to_contain_text("1 paused")
        self.page.reload()
        expect(self.page.locator("#conn")).to_contain_text("Live")
        self.page.locator("#limits-title").click()
        expect(self.page.locator("#limits-list .need-watch-budget").get_by_role("button", name="Allow 10 more", exact=True)).to_be_visible()

    def test_ready_to_implement_stays_actionable_after_send_back(self):
        self.show("settled")
        card = self.page.locator("#needs-list .need-settled")
        card.get_by_role("button", name="Send back…", exact=True).click()
        card.get_by_label("What should change?").fill("Use the smaller plan")
        card.get_by_role("button", name="Send back", exact=True).click()
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        receipt, = self.pending_sends.values()
        self.assertEqual(receipt["session_id"], "asst")
        self.page.reload()
        self.page.get_by_role("button", name="Undo", exact=True).click()
        expect(card.get_by_label("What should change?")).to_be_visible()
        expect(card.get_by_label("What should change?")).to_have_value("Use the smaller plan")
        self.assertEqual(receipt["status"], "cancelled")
        expect(self.page.locator("#sv-msg")).to_have_value("")
        self.assertNotIn("/api/questions/s2/start", self.bodies)
        expect(card.get_by_role("button", name="Start implementation", exact=True)).to_be_enabled()
        expect(card.get_by_role("button", name="Send back…", exact=True)).to_be_enabled()
        card.get_by_role("button", name="Send back", exact=True).click()
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible(timeout=1000)
        self.assertEqual(sorted(r["status"] for r in self.pending_sends.values()), ["cancelled", "pending"])

    def test_inbox_lost_stage_reply_retries_once_and_preserves_later_edit_and_refs(self):
        self.page.clock.install()
        self.desk["sessions"].append({"id": "inbox-worker", "name": "Worker", "state": "running"})
        self.show("attention", attention={"session_id": "inbox-worker"})
        self.page.evaluate("""() => { const fetch = window.fetch; let lose = true;
          window.fetch = async (...args) => { const r = await fetch(...args);
            if (lose && args[0].endsWith('/message')) {
              lose = false; await r.text(); throw new TypeError('Response lost after commit');
            } return r; }; }""")
        card = self.page.locator("#needs-list .need-attention")
        card.get_by_role("button", name="Reply…").click()
        ta = card.get_by_label("Your reply")
        ta.fill("Original @Ass")
        card.locator("[role=option][data-id=assistant]").click()
        card.get_by_role("button", name="Send reply").click()
        retry = self.page.get_by_role("button", name="Retry send")
        expect(retry).to_be_visible()
        path, = [p for _, p in self.posts if p.endswith("/message")]
        self.assertEqual(path, "/api/sessions/inbox-worker/message")
        first = self.bodies[path].copy()
        self.assertIn('agent:assistant "Assistant"', first["text"])
        self.assertTrue(first["undo"])
        ta.fill("Later @W")
        card.locator("[role=option][data-kind=project]").click()
        later = ta.input_value()
        self.page.clock.fast_forward(5100)
        delivered = self.page.evaluate("""id => import('/ui/modules/core.js')
          .then(m => m.api('GET','/api/message-intents/'+id))""", first["request_id"])
        self.assertEqual(delivered["status"], "sent")
        retry.click()
        expect(card.locator(".sent-note")).to_be_visible()
        expect(ta).to_have_value(later)
        expect(card.locator("[data-reference='project:1']")).to_be_visible()
        self.assertEqual(self.bodies[path], first)
        self.assertEqual(list(self.pending_sends), [first["request_id"]])
        self.assertEqual(self.posts.count(("POST", path)), 2)

    def test_inbox_undo_restores_original_refs_to_the_form_after_an_edit(self):
        self.show("settled")
        card = self.page.locator("#needs-list .need-settled")
        card.get_by_role("button", name="Send back…").click()
        ta = card.get_by_label("What should change?")
        ta.fill("Revise @Ass")
        card.locator("[role=option][data-id=assistant]").click()
        raw = ta.input_value()
        card.get_by_role("button", name="Send back", exact=True).click()
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        ta.fill("Also check @W")
        card.locator("[role=option][data-kind=project]").click()
        later = ta.input_value()
        self.page.get_by_role("button", name="Undo", exact=True).click()
        expect(ta).to_have_value(raw + "\n" + later)
        for ref in ["agent:assistant", "project:1"]:
            expect(card.locator(f"[data-reference='{ref}']")).to_be_visible()
        self.assertEqual([r["status"] for r in self.pending_sends.values()], ["cancelled"])

    def test_inbox_confirmation_preserves_an_identical_but_retyped_draft(self):
        self.page.clock.install()
        self.show("settled")
        card = self.page.locator("#needs-list .need-settled")
        card.get_by_role("button", name="Send back…").click()
        ta = card.get_by_label("What should change?")
        ta.fill("Same words")
        send = card.get_by_role("button", name="Send back", exact=True)
        send.click()
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        ta.fill("")
        ta.fill("Same words")
        send.click()
        self.page.clock.fast_forward(5100)
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0)
        expect(ta).to_have_value("Same words")
        self.assertEqual(len([p for _, p in self.posts if p.endswith("/message")]), 1)

    def test_inbox_confirmation_races_another_tabs_edit_on_the_origin_draft(self):
        self.check_inbox_confirmation_race(reload_editor=False)

    def test_inbox_edit_survives_reload_before_origin_lock_and_delivery_confirmation(self):
        self.check_inbox_confirmation_race(reload_editor=True)

    def open_submitted_inbox_tabs(self, *, opener=False):
        self.page.clock.install()
        self.page.clock.pause_at(self.page.evaluate("new Date(Date.now()+1000).toISOString()"))
        self.show("attention")
        if opener:
            with self.page.expect_popup() as popup:
                self.page.evaluate("void window.open('about:blank')")
            editor = popup.value
        else:
            editor = self.context.new_page()
        editor.route("**/*", self.route)
        editor.goto(self.page.url)
        for page in [self.page, editor]:
            page.locator("#needs-list").get_by_role("button", name="Reply…").click()
        card = self.page.locator("#needs-list .need-attention")
        card.get_by_label("Your reply").fill("Submitted revision")
        card.get_by_role("button", name="Send reply").click()
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        key = editor.evaluate("Object.keys(localStorage).find(k => k.startsWith('krino.message-draft.') && k.includes('.inbox-msg:') && k.endsWith(']'))")
        return editor, card, key

    def test_inbox_edit_interleaving_allocates_above_the_displayed_revision(self):
        editor, _, key = self.open_submitted_inbox_tabs(opener=True)
        field = editor.get_by_label("Your reply")
        self.page.evaluate("""k => new Promise(ready => { navigator.locks.request(k, async () => {
          const submitted = JSON.parse(localStorage.getItem(k));
          localStorage.setItem(k, JSON.stringify({...submitted, order: 10}));
          const raw = 'Displayed @W', version = crypto.randomUUID(), slot = k + ':edit:' + version;
          const refs = [{kind:'project', id:'1', label:'W', start:raw.indexOf('@'), end:raw.length}];
          localStorage.setItem(slot, JSON.stringify({raw, refs, version, order:11}));
          window.promoteDisplayed = () => {
            const edit = localStorage.getItem(slot);
            if (edit === null) throw new Error('The displayed slot disappeared before promotion');
            localStorage.setItem(k, edit);
            localStorage.removeItem(slot);
          };
          await new Promise(release => { window.releaseDraft = release; ready(); });
          delete window.promoteDisplayed;
        }); })""", key)
        try:
            expect(field).to_have_value("Displayed @W")
            chip = editor.locator("#needs-list [data-reference='project:1']")
            expect(chip).to_be_visible()
            self.assertEqual(editor.evaluate("k => JSON.parse(localStorage[k]).order", key), 10)
            field.press("End")
            # Move the slot in the holder's realm immediately after a real canonical read, if
            # the input handler makes one. A lock-based allocator won't read until after release.
            field.evaluate("""(ta, key) => {
              const read = Storage.prototype.getItem;
              let moved = false;
              const move = () => { if (!moved) { window.opener.promoteDisplayed(); moved = true; } };
              ta.addEventListener('input', () => {
                Storage.prototype.getItem = function(k) {
                  const value = read.call(this, k);
                  if (this === localStorage && k === key) move();
                  return value;
                };
              }, {capture:true, once:true});
              ta.addEventListener('input', () => { Storage.prototype.getItem = read; move(); }, {once:true});
            }""", key)
            editor.keyboard.insert_text(" after promotion")
            later = "Displayed @W after promotion"
            held, allocated = self.page.evaluate("""k => [JSON.parse(localStorage[k]),
              Object.keys(localStorage).filter(s => s.startsWith(k + ':edit:'))
                .map(s => JSON.parse(localStorage[s])).filter(d => d.order != null)]""", key)
            self.assertEqual((held["order"], held["raw"]), (11, "Displayed @W"))
        finally:
            self.page.evaluate("window.releaseDraft()")
        saved = editor.evaluate("k => navigator.locks.request(k, () => JSON.parse(localStorage[k]))", key)
        self.assertGreaterEqual(saved["order"], 12, "the successor reused the displayed revision")
        self.assertEqual(allocated, [], "a numbered edit was allocated outside the held origin lock")
        self.assertEqual((saved["raw"], saved["refs"]), (later, held["refs"]))
        with self.page.expect_response("**/api/message-intents/*") as confirmation:
            self.page.clock.fast_forward(5100)
        self.assertEqual(confirmation.value.json()["status"], "sent")
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0)
        editor.reload()
        editor.locator("#needs-list").get_by_role("button", name="Reply…").click()
        expect(field).to_have_value(later)
        expect(chip).to_be_visible()
        self.assertEqual([p for _, p in self.posts if p.endswith("/message")], ["/api/assistant/message"])

    def check_inbox_confirmation_race(self, reload_editor):
        editor, card, key = self.open_submitted_inbox_tabs()
        submitted = editor.evaluate("k => JSON.parse(localStorage[k])", key)
        holder = self.page if reload_editor else editor
        holder.evaluate("""k => new Promise(ready => { navigator.locks.request(k, () =>
          new Promise(release => { window.releaseDraft = release; ready(); })); })""", key)
        try:
            field = editor.get_by_label("Your reply")
            field.fill("Other tab's revision @W")
            editor.locator("#needs-list [role=option][data-kind=project]").click()
            later = field.input_value()
            with self.page.expect_response("**/api/message-intents/*") as confirmation:
                self.page.clock.fast_forward(5100)
            self.assertEqual(confirmation.value.json()["status"], "sent")
            self.assertEqual(editor.evaluate("k => JSON.parse(localStorage.getItem(k))", key), submitted,
                             "neither the edit nor the conditional deletion may bypass the origin lock")
            editor.wait_for_function("""async k => new Set((await navigator.locks.query()).pending
              .filter(l => l.name === k).map(l => l.clientId)).size === 2""", arg=key)
            expect(self.page.locator("#pending-sends")).to_contain_text("Sent. The agent picks it up", timeout=1000)
            if reload_editor:
                editor.reload()
                expect(field).to_have_value(later, timeout=1500)
                expect(editor.locator("#needs-list [data-reference='project:1']")).to_be_visible()
                field.press("End")
                editor.keyboard.insert_text("after reload")
                later = field.input_value()
                self.assertEqual(editor.evaluate("k => JSON.parse(localStorage[k])", key), submitted)
        finally:
            holder.evaluate("window.releaseDraft()")
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0)
        card.get_by_label("Your reply").press("Tab")
        self.page.clock.fast_forward(200)
        expect(card.locator(".sent-note")).to_be_visible()
        saved = editor.evaluate("k => JSON.parse(localStorage.getItem(k))", key)
        self.assertIsNotNone(saved, "confirmation deleted the other tab's edit")
        self.assertEqual(saved["raw"], later)
        self.assertNotEqual(saved["version"], submitted["version"])
        editor.reload()
        editor.locator("#needs-list").get_by_role("button", name="Reply…").click()
        expect(field).to_have_value(later)
        expect(editor.locator("#needs-list [data-reference='project:1']")).to_be_visible()
        self.assertEqual([p for _, p in self.posts if p.endswith("/message")], ["/api/assistant/message"])

    def test_inbox_confirmation_does_not_clear_a_later_edit_that_could_not_be_saved(self):
        self.page.clock.install()
        self.show("settled")
        card = self.page.locator("#needs-list .need-settled")
        card.get_by_role("button", name="Send back…").click()
        ta = card.get_by_label("What should change?")
        ta.fill("Original")
        card.get_by_role("button", name="Send back", exact=True).click()
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        self.page.evaluate("""() => { const set = Storage.prototype.setItem;
          Storage.prototype.setItem = function(k,v) {
            if (k.includes('.inbox-msg:')) throw new DOMException('No space','QuotaExceededError');
            return set.call(this,k,v);
          }; }""")
        ta.fill("Later @Ass")
        card.locator("[role=option][data-id=assistant]").click()
        later = ta.input_value()
        self.page.clock.fast_forward(5100)
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0)
        expect(ta).to_have_value(later)
        expect(card.locator("[data-reference='agent:assistant']")).to_be_visible()
        expect(card.get_by_role("status")).to_contain_text("could not be saved", ignore_case=True)

    def test_withdrawn_inbox_card_does_not_hide_unsent_edits(self):
        self.page.clock.install()
        self.show("attention")
        card = self.page.locator("#needs-list .need-attention")
        card.get_by_role("button", name="Reply…").click()
        ta = card.get_by_label("Your reply")
        ta.fill("Delivered reply")
        card.get_by_role("button", name="Send reply").click()
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        ta.fill("Unsent follow-up @Ass")
        card.locator("[role=option][data-id=assistant]").click()
        raw = ta.input_value()
        ta.press("Tab")
        self.desk["needs_you"].clear()
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        expect(card).to_have_count(0)
        self.page.clock.fast_forward(5100)
        copy = self.page.locator("#pending-sends").get_by_role("button", name="Copy text")
        expect(copy).to_be_visible()
        self.page.reload()
        expect(copy).to_be_visible()
        self.page.evaluate("Object.defineProperty(navigator,'clipboard',{value:{writeText:async t=>{window.copied=t;}}})")
        copy.click()
        copied = self.page.evaluate("window.copied")
        self.assertIn(raw, copied)
        self.assertIn('agent:assistant "Assistant"', copied)
        self.assertNotIn("Delivered reply", copied)
        self.assertEqual(len([p for _, p in self.posts if p.endswith("/message")]), 1)

    def test_blocked_send_back_needs_the_mission_owner(self):
        self.show("blocked", blocked={"session_id": None})
        card = self.page.locator("#needs-list .need-blocked-mission")
        expect(card.get_by_role("button", name="Send back…", exact=True)).to_be_disabled()
        for label in ("Fix and resume…", "Cancel mission"):
            expect(card.get_by_role("button", name=label, exact=True)).to_be_enabled()
        self.show("blocked")
        expect(self.page.locator("#needs-list .need-blocked-mission").get_by_role("button", name="Send back…", exact=True)).to_be_enabled()

    def set_missions(self, *tasks):
        self.desk["tasks"] = [{"workspace": "C:\\w", "title": "Mission", **task} for task in tasks]

    def test_stalled_card_for_a_blocked_current_mission_offers_fix_and_resume(self):
        self.set_missions(
            {"id": 3, "code": "T-3", "status": "done", "owner_session": "asst"},
            {"id": 7, "code": "T-7", "status": "blocked", "owner_session": "asst", "parent_id": 1})
        self.show("stalled", stalled={"reason": "blocked"})
        card = self.page.locator("#needs-list .need-stalled")
        self.assertEqual([t.strip() for t in card.locator("[data-decision]").all_inner_texts()],
                         ["Fix and resume…", "Send back…", "Stop"])
        card.get_by_role("button", name="Fix and resume…", exact=True).click()
        expect(card.get_by_label("Recovery action")).to_be_visible()
        card.locator(".need-more summary").click()
        expect(card.get_by_role("button", name="Resume", exact=True)).to_have_count(1)

    def test_stalled_card_keeps_plain_resume_when_the_current_mission_is_not_blocked(self):
        self.set_missions(
            {"id": 3, "code": "T-3", "status": "blocked", "owner_session": "asst", "reviewed": True},
            {"id": 7, "code": "T-7", "status": "active", "owner_session": "asst"})
        self.show("stalled", stalled={"reason": "ended"})
        card = self.page.locator("#needs-list .need-stalled")
        self.assertEqual([t.strip() for t in card.locator("[data-decision]").all_inner_texts()],
                         ["Resume", "Send back…", "Stop"])

    def blocked_send_back(self, target):
        self.set_missions({"id": 7, "code": "T-7", "status": "blocked", "owner_session": "asst"})
        self.api_post["/api/tasks/7/action"] = {"task":{"id":7,"status":"blocked"}, "follow_up":target}
        self.show("blocked")
        card = self.page.locator("#needs-list .need-blocked-mission")
        card.get_by_role("button", name="Send back…", exact=True).click()
        card.get_by_label("What should change?").fill("Try the other folder")
        card.get_by_role("button", name="Send back", exact=True).click()
        self.page.wait_for_timeout(200)
        self.assertEqual([p for p in self.posts if p[1] == "/api/tasks/7/action"], [("POST", "/api/tasks/7/action")])
        self.assertEqual(self.bodies["/api/tasks/7/action"], {"action": "follow_up", "text": "Try the other folder"})
        return card

    def test_blocked_send_back_to_the_owner_says_it_was_sent(self):
        self.blocked_send_back({"kind":"owner","session_id":"asst","task_id":7})
        expect(self.page.locator("#toasts")).to_contain_text("Sent back to the agent")

    def test_blocked_send_back_that_starts_a_separate_mission_says_so_and_keeps_the_card(self):
        card = self.blocked_send_back({"kind":"separate","task_id":10})
        expect(self.page.locator("#toasts")).to_contain_text("separate follow-up mission was started")
        expect(self.page.locator("#toasts")).not_to_contain_text("Sent back to the agent")
        for label in ("Fix and resume…", "Send back…", "Cancel mission"):
            expect(card.get_by_role("button", name=label, exact=True)).to_be_enabled()


class HomeConversationTests(WorkbenchHarness):
    def setUp(self):
        super().setUp()
        self.desk["settings"]["assistant_name"] = "Friday"
        self.desk["agents"][0]["name"] = "Friday"
        self.desk["sessions"][0].update({"tool": "copilot", "model": "gpt-test", "state": "idle"})

    def tool_events(self):
        def tool(i, call, run):
            return [{"id": i, "type": "TOOL_CALL_START", "toolCallId": call, "toolCallName": f"tool-{call}", "run_id": run},
                    {"id": i + 1, "type": "TOOL_CALL_RESULT", "toolCallId": call, "content": "ok", "success": True, "run_id": run}]
        return [
            {"id": 1, "type": "RUN_STARTED", "runId": "r1"},
            *tool(2, "a", "r1"), *tool(4, "b", "r1"),
            {"id": 6, "type": "RUN_FINISHED", "runId": "r1"},
            {"id": 7, "type": "RUN_STARTED", "runId": "r2"},
            *tool(8, "c", "r2"),
            {"id": 10, "type": "RUN_FINISHED", "runId": "r2"},
        ]

    def test_home_keeps_assistant_separate_and_workspace_activity_on_demand(self):
        self.desk["workflow_runs"] = [{"id": "run1", "workflow_id": "wf1", "status": "running", "workspace": "C:\\w",
                                       "steps": [{"id": 1, "step_key": "build", "attempt": 1, "status": "running"}]}]
        self.open()
        expect(self.page.locator("#sv-composer")).to_be_hidden()
        expect(self.page.locator("#inspector-body")).to_be_hidden()
        self.open_activity()
        needs = self.page.locator("#insp-needs")
        working = self.page.locator("#insp-working")
        expect(needs).to_contain_text("Needs you")
        expect(needs.get_by_role("link", name="Open Inbox").first).to_have_attribute("href", "#/inbox")
        expect(working).to_contain_text("Working now")
        expect(working).to_contain_text("Ship it")
        self.assertEqual(self.page.locator("#inspector [role=tab], #inspector-tabs").count(), 0)
        self.assertEqual(self.overflow(), 0)
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.assertEqual(self.overflow(), 0)

    def test_home_shows_no_raw_kind_keys(self):
        cards = card_fixtures()
        self.desk.pop("grouped_needs", None)
        self.desk["needs_you"] = list(cards.values())
        self.open_activity()
        text = self.page.locator("#insp-needs").inner_text()
        self.assertIsNone(re.search(r"workflow gate|watch budget|message budget|routine paused", text, re.I), text)
        self.assertGreaterEqual(self.page.locator("#insp-needs [data-need-tag]").count(), len(cards))

    def test_assistant_header_uses_assistant_name(self):
        self.open()
        self.page.get_by_role("link", name="Talk to Friday").click()
        head = self.page.locator("#sv-head")
        expect(head.locator("h1")).to_have_text("Friday")
        expect(self.page.locator("#rail-assistant")).to_have_text("Friday")
        expect(head).to_contain_text("Your assistant · ")
        expect(head).to_contain_text("gpt-test")
        expect(self.page.locator("#sv-msg")).to_have_attribute("placeholder", "Ask Friday…")
        head.get_by_label("More actions").click()
        expect(head.get_by_role("button", name="Open in terminal")).to_be_visible()
        expect(head.get_by_text("Start a fresh conversation")).to_be_visible()

    def test_stopped_current_assistant_is_read_without_resuming(self):
        stopped = {**self.desk["sessions"].pop(), "state": "stopped", "runs": 2}
        self.desk.update(needs_you=[], grouped_needs=[])
        self.desk["settings"]["home_name"] = "Bridge"
        self.page.route("**/api/sessions/asst", lambda r: r.fulfill(json={
            "session": stopped, "events": self.tool_events(), "output": [], "runs": []}))
        self.open("#/assistant")
        expect(self.page.locator("#sv-head")).to_contain_text("Your assistant · stopped")
        expect(self.page.locator("#rail-home")).to_have_text("Bridge")
        expect(self.page.locator("#sv-composer")).to_be_visible()
        expect(self.page.locator("#rail-assistant")).to_have_attribute("aria-current", "page")
        self.assertFalse(set(self.posts) - {("POST", "/api/sessions/asst/stream-ticket")}, self.posts)

    def prompts_page(self, product):
        self.desk["settings"]["product_name"] = product
        prompts = [{"id": i, "type": "CUSTOM", "name": "krino.prompt", "value": {"kind": kind, "text": f"text {kind}"}}
                   for i, kind in enumerate(("nudge", "schedule", "children", "subtasks", "resume"), 1)]
        self.page.route("**/api/sessions/asst", lambda r: r.fulfill(
            json={"session": self.desk["sessions"][0], "events": prompts, "output": [], "runs": []}))
        self.open("#/assistant")
        return self.page.locator("#tl-list .tl-msg.prompt .tl-msg-head")

    def test_system_prompts_are_attributed_to_the_product_not_the_assistant(self):
        heads = self.prompts_page("Atlas")
        expect(heads).to_have_count(5)
        texts = heads.all_inner_texts()
        self.assertTrue(any("Nudge from Atlas" in t for t in texts), texts)
        for text in texts:
            self.assertIn("Atlas", text)
            self.assertNotIn("Friday", text)
        self.assertNotIn("Nudge from Friday", self.page.locator("#view-session").inner_text())

    def test_system_prompts_say_krino_by_default(self):
        heads = self.prompts_page("Krino")
        expect(heads).to_have_count(5)
        self.assertTrue(any("Nudge from Krino" in t for t in heads.all_inner_texts()))

    def test_home_kind_tags_use_the_glossary_words_gate_and_result(self):
        cards = card_fixtures()
        self.desk.pop("grouped_needs", None)
        self.desk["needs_you"] = [cards["gate"], cards["review"]]
        self.open_activity()
        tags = [t.strip() for t in self.page.locator("#insp-needs [data-need-tag]").all_inner_texts()]
        self.assertEqual(sorted(tags), ["Gate", "Result"])

    def test_home_kind_tags_keep_aa_contrast_for_every_accent(self):
        cards = card_fixtures()
        self.desk.pop("grouped_needs", None)
        self.desk["needs_you"] = [cards["gate"]]
        self.open_activity()
        self.page.add_style_tag(content="*{transition:none!important}")
        for accent in SWATCHES:
            with self.subTest(accent=accent):
                self.desk["settings"]["accent"] = accent
                self.page.evaluate("import('/ui/modules/core.js').then((m) => m.poll())")
                self.page.wait_for_function(
                    "(a) => getComputedStyle(document.documentElement).getPropertyValue('--accent').trim() === a", arg=accent)
                pair = self.page.evaluate(
                    "() => { const s = getComputedStyle(document.querySelector('#insp-needs .insp-tag'));"
                    " return [s.color, s.backgroundColor]; }")
                self.assertNotIn("/", pair[1])
                self.assertGreaterEqual(contrast(channels(pair[0]), channels(pair[1])), 4.5)

    def test_tool_steps_fold_per_turn(self):
        events = self.tool_events()
        for event in events:
            event["id"] *= 2
        events.insert(3, {"id": 7, "type": "TEXT_MESSAGE_START", "messageId": "aside", "role": "assistant", "run_id": "r1"})
        self.page.route("**/api/sessions/asst", lambda r: r.fulfill(
            json={"session": self.desk["sessions"][0], "events": events, "output": [], "runs": []}))
        self.open("#/assistant")
        groups = self.page.locator("#tl-list .tl-steps")
        expect(groups).to_have_count(2)
        self.assertEqual([t.strip() for t in groups.locator("> summary").all_inner_texts()],
                         ["What I did (2 steps)", "What I did (1 step)"])
        self.assertEqual(groups.nth(0).locator(".tl-tool").count(), 2)
        self.assertEqual(groups.nth(1).locator(".tl-tool").count(), 1)


class FreshConversationTests(WorkbenchHarness):
    def open(self, fragment="#/assistant"):
        super().open(fragment)

    def fresh_button(self):
        head = self.page.locator("#sv-head")
        head.get_by_label("More actions").click()
        return head.get_by_role("button", name="Start a fresh conversation")

    def started(self):
        """The server's answer: a new unused session becomes current and the old one is kept as history."""
        self.desk["sessions"].append({"id": "asst2", "agent_id": "assistant", "state": "idle", "runs": 0, "title": "Friday",
                                      "tool": "copilot", "model": "gpt-test"})
        self.desk["assistant"] = {"session_id": "asst2", "agent_id": "assistant",
                                  "history": [{"session_id": "asst", "created_at": STAMP, "updated_at": STAMP}]}

    def setUp(self):
        super().setUp()
        self.desk["settings"]["assistant_name"] = "Friday"
        self.desk["agents"][0]["name"] = "Friday"
        self.desk["sessions"][0].update({"tool": "copilot", "model": "gpt-test", "state": "idle", "runs": 3})
        self.desk["assistant"]["history"] = []
        self.desk["needs_you"] = []

    def test_idle_with_pending_decision_cannot_rotate_and_menu_returns_focus(self):
        self.desk["needs_you"] = [card_fixtures()["approval"] | {"session_id":"asst"}]
        self.open()
        button = self.fresh_button()
        expect(button).to_be_disabled()
        self.assertIn("decision waiting",button.get_attribute("title"))
        self.page.keyboard.press("Escape")
        expect(self.page.locator("#sv-head summary")).to_be_focused()
        expect(button).to_be_hidden()

    def test_fresh_conversation_posts_then_home_follows_the_new_one_and_keeps_history(self):
        self.api_post["/api/assistant/fresh"] = {"ok": True, "session_id": "asst2", "created": True}
        self.open()
        button = self.fresh_button()
        expect(button).to_be_enabled()
        self.started()
        with self.page.expect_request("**/api/assistant/fresh"):
            button.click()
        self.assertEqual(self.bodies["/api/assistant/fresh"], {"session_id": "asst"})
        self.page.wait_for_function("() => document.querySelector('#sv-head')?.dataset.sig && !document.querySelector('#sv-head .sv-menu[open]')")
        self.page.locator("#sv-head").get_by_label("More actions").click()
        expect(self.page.locator("#sv-head").get_by_text("Earlier conversations")).to_be_visible()
        expect(self.page.locator("#sv-head").get_by_role("link", name=re.compile("Conversation from"))).to_have_attribute("href", "#/session/asst")
        expect(self.page.locator("#sv-head").get_by_role("button", name="Start a fresh conversation")).to_be_disabled()

    def test_fresh_conversation_is_disabled_while_unsafe(self):
        self.open()
        for patch, reason in (({"state": "running"}, "is working"), ({"pending": "message"}, "words waiting"),
                              ({"state": "needs_you"}, "waiting for you"), ({"runs": 0}, "already fresh")):
            with self.subTest(patch=patch):
                self.desk["sessions"][0].update({"state": "idle", "pending": None, "runs": 3})
                self.desk["sessions"][0].update(patch)
                self.page.reload()
                expect(self.page.locator("#conn")).to_contain_text("Live")
                button = self.fresh_button()
                expect(button).to_be_disabled()
                self.assertIn(reason, button.get_attribute("title"))
        self.assertNotIn(("POST", "/api/assistant/fresh"), self.posts)

    def test_fresh_conversation_refusal_is_shown_and_changes_nothing(self):
        self.api_errors["/api/assistant/fresh"] = (409, "ASSISTANT_CONVERSATION_BUSY", "Friday is working right now.")
        self.open()
        self.fresh_button().click()
        expect(self.page.locator("#toasts")).to_contain_text("Friday is working right now.")
        self.assertEqual(self.page.evaluate("location.hash"), "#/assistant")
        expect(self.page.locator("#sv-head h1")).to_have_text("Friday")

    def test_late_fresh_answer_does_not_pull_the_operator_back(self):
        held = []
        self.page.route("**/api/assistant/fresh", lambda r: held.append(r))
        self.open("#/session/asst")
        self.fresh_button().click()
        self.page.wait_for_function("() => document.querySelector('#sv-head button.busy')")
        self.page.evaluate("location.hash = '#/inbox'")
        self.started()
        held[0].fulfill(json={"ok": True, "session_id": "asst2", "created": True})
        self.page.wait_for_timeout(600)
        self.assertEqual(self.page.evaluate("location.hash"), "#/inbox")

    def test_fresh_answer_on_the_old_conversation_page_selects_the_new_one(self):
        self.api_post["/api/assistant/fresh"] = {"ok": True, "session_id": "asst2", "created": True}
        self.open("#/session/asst")
        button = self.fresh_button()
        self.started()
        button.click()
        self.page.wait_for_function("() => location.hash === '#/session/asst2'")

    def test_every_earlier_conversation_is_reachable_from_the_menu(self):
        self.desk["assistant"]["history"] = [
            {"session_id": f"old{i}", "created_at": STAMP, "updated_at": STAMP} for i in range(30)]
        self.open()
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.page.locator("#sv-head").get_by_label("More actions").click()
        links = self.page.locator("#sv-head .sv-history a")
        expect(links).to_have_count(30)
        links.last.scroll_into_view_if_needed()
        expect(links.last).to_have_attribute("href", "#/session/old29")
        self.assertEqual(self.overflow(), 0)
        links.last.click()
        self.page.wait_for_function("() => location.hash === '#/session/old29'")


class BoardProjectSearchTests(WorkbenchHarness):
    def test_stopped_non_assistant_is_reachable_without_starting_it(self):
        self.api_get["/api/conversations"] = (200, {"conversations":[
            {"id":"archived-writer","name":"Earlier writer work","state":"stopped","workspace":"C:\\w"}],"next":None})
        self.open("#/missions")
        self.page.get_by_role("tab", name="Conversations").click()
        link = self.page.get_by_role("link", name=re.compile("Earlier writer work"))
        expect(link).to_have_attribute("href","#/session/archived-writer")
        self.assertEqual(self.posts, [])

    def setUp(self):
        super().setUp()
        self.desk["settings"]["assistant_name"] = "Friday"
        self.desk["agents"][0]["name"] = "Friday"
        wf = {"phases": [{"id": "p", "title": "Build"}],
              "steps": [{"id": "a", "phaseId": "p", "state": "done"}, {"id": "b", "phaseId": "p", "state": "working"}]}
        self.desk["sessions"] += [
            {"id": "w1", "agent_id": "writer", "state": "running", "name": "T-22 Working", "task_id": 22, "workflow": wf},
            {"id": "w2", "agent_id": "writer", "state": "running", "name": "T-23 Quiet", "task_id": 23},
        ]
        self.desk["agents"].append({"id": "writer", "name": "Writer", "role": "Writer"})
        self.desk["tasks"] = [
            {"id": 21, "code": "T-21", "title": "Ready mission", "status": "open", "ready": True, "workspace": "C:\\w"},
            {"id": 22, "code": "T-22", "title": "Working mission", "status": "active", "owner_session": "w1", "workspace": "C:\\w"},
            {"id": 23, "code": "T-23", "title": "Quiet mission", "status": "active", "owner_session": "w2", "workspace": "C:\\w"},
            {"id": 24, "code": "T-24", "title": "Question mission", "status": "active", "workspace": "C:\\w"},
            {"id": 25, "code": "T-25", "title": "Blocked mission", "status": "blocked", "note": "No access", "workspace": "C:\\w"},
            {"id": 26, "code": "T-26", "title": "Done mission", "status": "done", "result": "Shipped", "workspace": "C:\\w"},
            {"id": 27, "code": "T-27", "title": "Waiting mission", "status": "open", "waiting_on": [21], "workspace": "C:\\w"},
        ]
        self.desk["needs_you"] = [{**self.question, "task_id": 24, "code": "T-24", "title": "Pick"}]
        self.desk["grouped_needs"] = []
        self.desk["schedules"] = [{"id": "s1", "name": "Legacy nightly", "every_minutes": 60, "enabled": True, "workspace": "C:\\w"}]
        self.desk["routines"] = [{"id": "r1", "name": "Weekly sweep", "agent_id": "writer", "workspace": "C:\\w", "workspace_id": 1,
                                  "repeat": {"kind": "interval", "every_minutes": 60}, "enabled": True, "revision": 1}]
        self.api_get["/api/projects/1"] = (200, {
            "project": {**self.desk["workspaces"][0], "missions_open": 2, "working": 1},
            "missions": self.desk["tasks"][:2], "channel": [], "messages": [], "memory": []})

    def board_columns(self):
        return self.page.evaluate("""() => [...document.querySelectorAll('#work-board .wcol')].map((col) => ({
            title: col.querySelector('.wcol-head').firstChild.nextSibling.textContent,
            codes: [...col.querySelectorAll('.tchip-code')].map((c) => c.textContent)}))""")

    def test_board_has_five_columns_and_one_status_per_mission(self):
        self.open("#/missions")
        expect(self.page.locator("#work-board .wcol")).to_have_count(5)
        columns = self.board_columns()
        self.assertEqual([c["title"] for c in columns], ["Ready", "Working", "Needs you", "Blocked", "Done"])
        self.assertEqual([c["codes"] for c in columns], [
            ["T-21"], ["T-22", "T-23"], ["T-24"], ["T-25", "T-27"], ["T-26"]])
        cards = self.page.locator("#work-board .tchip")
        expect(cards).to_have_count(7)
        for i in range(7):
            self.assertEqual(cards.nth(i).locator("[data-board-status]").count(), 1)
        for title, status in (("Ready", "ready"), ("Working", "working"), ("Needs you", "needs"), ("Blocked", "blocked"), ("Done", "done")):
            col = self.page.locator("#work-board .wcol", has=self.page.get_by_text(title, exact=True))
            for badge in col.locator("[data-board-status]").all():
                self.assertEqual(badge.get_attribute("data-board-status"), status)
        working = self.page.locator("#work-board .tchip", has_text="T-22")
        bar = working.get_by_role("progressbar")
        expect(bar).to_have_attribute("aria-valuenow", "50")
        expect(working).to_contain_text("Writer")
        expect(working).to_contain_text("Working mission")
        quiet = self.page.locator("#work-board .tchip", has_text="T-23").get_by_role("progressbar")
        expect(quiet).to_have_count(1)
        self.assertIsNone(quiet.get_attribute("aria-valuenow"))
        self.assertEqual(self.page.locator("#work-board .tchip", has_text="T-24").get_by_role("progressbar").count(), 0)
        self.assertEqual(self.page.locator("#work-board .tchip", has_text="T-26").get_by_role("progressbar").count(), 0)
        self.assertEqual(self.posts, [])
        for width, height in ((1440, 900), (390, 844)):
            self.page.set_viewport_size({"width": width, "height": height})
            self.assertLessEqual(self.overflow(), 0, f"board overflows at {width}px")

    def test_conversations_tab_lists_conversations(self):
        self.desk["assistant"]["history"] = [
            {"session_id": "old1", "created_at": STAMP, "updated_at": STAMP},
            {"session_id": "old2", "created_at": STAMP, "updated_at": STAMP},
            {"session_id": "old1", "created_at": STAMP, "updated_at": STAMP}]
        self.open("#/missions")
        tabs = self.page.locator("#missions-tabs [role=tab]")
        expect(tabs).to_have_text(["Board", "Conversations"])
        expect(tabs.nth(0)).to_have_attribute("aria-selected", "true")
        expect(self.page.locator("#work-board")).to_be_visible()
        expect(self.page.locator("#agents-list")).not_to_be_visible()
        self.assertEqual(self.page.locator(".home-side, #side-tabs, #board-form").count(), 0)
        tabs.nth(0).focus()
        self.page.keyboard.press("ArrowRight")
        expect(tabs.nth(1)).to_have_attribute("aria-selected", "true")
        expect(self.page.locator("#agents-list")).to_be_visible()
        expect(self.page.locator("#work-board")).not_to_be_visible()
        expect(self.page.locator("#agents-list")).to_contain_text(re.compile(r"T-22\s*Working"))
        earlier = self.page.locator("#earlier-conversations")
        expect(earlier).to_contain_text("Earlier conversations with Friday")
        links = earlier.get_by_role("link")
        expect(links).to_have_count(2)
        self.assertEqual([links.nth(i).get_attribute("href") for i in range(2)], ["#/session/old1", "#/session/old2"])
        self.assertEqual(self.page.locator("#earlier-conversations a[href='#/session/asst']").count(), 0)
        self.assertEqual(self.overflow(), 0)
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.assertEqual(self.overflow(), 0)

    def project_tabs(self):
        self.open("#/projects/1")
        expect(self.page.locator("#project-tabs > [role=tab]")).to_have_count(3)
        expect(self.page.locator("#project-more-menu [role=tab]")).to_have_text(["Channel", "Routines", "Memory", "Workflows"])
        return self.page.locator("#project-tabs [role=tab]")

    def test_project_page_has_channel_routines_memory_tabs(self):
        # Channel, Routines, Memory and Workflows sit under More, so each one is opened through that menu.
        tabs = self.project_tabs()
        expect(tabs.nth(0)).to_have_attribute("aria-selected", "true")
        expect(self.page.locator('#project-overview [data-ov-item="task:21"]')).to_have_count(1)
        for hidden in ("#project-channel", "#project-routines", "#project-q", "#project-more-menu"):
            expect(self.page.locator(hidden)).not_to_be_visible()
        # The visible tabs stay on the arrow keys: Missions to Conversations, not into the hidden menu.
        tabs.nth(0).focus()
        self.page.keyboard.press("ArrowRight")
        expect(tabs.nth(1)).to_be_focused()
        expect(tabs.nth(1)).to_have_attribute("aria-selected", "true")
        tabs.nth(0).click()
        self.open_project_tab("Channel")
        expect(self.page.locator("#project-channel-form")).to_be_attached()
        expect(self.page.locator("#project-messages")).to_be_visible()
        expect(self.page.locator("#project-overview")).not_to_be_visible()
        self.open_project_tab("Routines")
        expect(self.page.locator("#project-routines")).to_contain_text("Weekly sweep")
        expect(self.page.locator("#project-routines")).not_to_contain_text("Legacy nightly")
        self.assertEqual(self.page.locator("#view-project").get_by_text("Legacy nightly").count(), 0)
        self.open_project_tab("Memory")
        with self.page.expect_request(lambda r: "/api/knowledge" in r.url and "workspace=" in r.url):
            self.page.locator("#project-q").fill("cache")
        self.assertEqual(self.page.locator("#project-tabs [role=tab][aria-selected=true]").count(), 1)
        for width in (1440, 390):
            self.page.set_viewport_size({"width": width, "height": 900})
            for name in ("Missions", "Conversations", "Settings", "Channel", "Routines", "Memory", "Workflows"):
                self.open_project_tab(name)
                self.assertLessEqual(self.overflow(), 0, f"{name} tab overflows at {width}px")
        self.page.goto("https://krino.test/#/projects")
        self.page.goto("https://krino.test/#/projects/1")
        expect(self.page.locator("#project-tabs [role=tab][aria-selected=true]")).to_contain_text("Missions")

    def memory_fixture(self):
        self.desk["workspaces"].append({"id": 2, "name": "Other", "path": "C:\\other"})
        self.api_get["/api/projects/2"] = (200, {"project": {"id": 2, "name": "Other", "path": "C:\\other"},
                                                 "missions": [], "channel": [], "messages": [], "memory": []})
        self.api_get["/api/knowledge"] = (200, {"items": [
            {"id": 5, "kind": "finding", "title": "<b>Cache</b> trick", "body": "x", "tags": "", "created_by": "operator", "at": STAMP, "workspace": "C:\\w"},
            {"id": 6, "kind": "finding", "title": "Other cache", "body": "y", "tags": "", "created_by": "operator", "at": STAMP, "workspace": "C:\\other"}]})

    def test_quick_jump_finds_memory_across_projects(self):
        self.memory_fixture()
        self.open("#/missions")
        self.page.keyboard.press("Control+k")
        with self.page.expect_request(lambda r: "/api/knowledge?q=cache" in r.url and "workspace" not in r.url):
            self.page.locator("#palette-input").fill("cache")
        options = self.page.locator("#palette-list [role=option]")
        found = options.filter(has_text="trick")
        expect(found).to_have_count(1)
        expect(found).to_contain_text("<b>Cache</b> trick")
        expect(found).to_contain_text("Memory")
        expect(found).to_contain_text("W")
        self.assertEqual(self.page.locator("#palette b").count(), 0)
        expect(options.filter(has_text="Other cache")).to_contain_text("Other")
        options.filter(has_text="Other cache").click()
        self.page.wait_for_function("() => location.hash === '#/projects/2'")
        expect(self.page.locator("#project-tabs [role=tab][aria-selected=true]")).to_have_text("Memory")
        expect(self.page.locator("#dlg-memory")).to_contain_text("Other cache")
        self.page.keyboard.press("Escape")
        self.page.keyboard.press("Control+k")
        expect(self.page.get_by_role("option", name=re.compile("Talk to Friday"))).to_have_count(1)

    def test_quick_jump_ignores_late_memory_answers(self):
        self.memory_fixture()
        held = []
        self.page.route("**/api/knowledge**", lambda r: held.append(r))
        self.open("#/missions")
        self.page.keyboard.press("Control+k")
        box = self.page.locator("#palette-input")
        box.fill("ca")
        self.page.wait_for_timeout(500)
        box.fill("cache")
        self.page.wait_for_timeout(500)
        self.assertEqual(len(held), 2)
        item = lambda title: {"id": 9, "kind": "finding", "title": title, "body": "", "tags": "", "created_by": "operator", "at": STAMP, "workspace": "C:\\w"}
        held[1].fulfill(json={"items": [item("Fresh answer")]})
        held[0].fulfill(json={"items": [item("Stale answer")]})
        self.page.wait_for_timeout(300)
        expect(self.page.locator("#palette-list")).to_contain_text("Fresh answer")
        expect(self.page.locator("#palette-list")).not_to_contain_text("Stale answer")
        self.page.keyboard.press("Escape")
        self.page.keyboard.press("Control+k")
        box.fill("cachx")
        self.page.wait_for_timeout(500)
        self.assertEqual(len(held), 3)
        self.page.keyboard.press("Escape")
        self.page.keyboard.press("Control+k")
        held[2].fulfill(json={"items": [item("Closed answer")]})
        self.page.wait_for_timeout(300)
        expect(self.page.locator("#palette-list")).not_to_contain_text("Closed answer")

    def test_channel_post_copy_says_channel_not_board(self):
        self.open("#/missions")
        body = self.page.locator("#view-missions").inner_text()
        self.assertIsNone(re.search(r"post to board|board posts?", body, re.I), body)
        self.project_tabs()
        self.open_project_tab("Channel")
        self.page.locator("#project-channel-add summary").click()
        expect(self.page.locator("#project-channel-form").get_by_role("button", name="Post to channel", exact=True)).to_be_visible()
        project = self.page.locator("#view-project").inner_text()
        self.assertIsNone(re.search(r"post to board|board", project, re.I), project)
        form = self.page.locator("#project-channel-form")
        form.get_by_label("Subject").fill("Heads up")
        form.get_by_label("Message").fill("Freeze at noon")
        form.get_by_role("button", name="Post to channel", exact=True).click()
        self.page.wait_for_timeout(300)
        self.assertEqual(self.bodies["/api/mail"], {"workspace": "C:\\w", "subject": "Heads up", "body": "Freeze at noon"})

    def test_quick_jump_opens_unscoped_memory_without_writing(self):
        self.api_get["/api/knowledge"] = (200, {"items": [
            {"id": 31, "kind": "gotcha", "title": "<i>Shared</i> rule", "body": "Never <b>force</b> push", "tags": "git,ops",
             "created_by": "operator", "at": STAMP}]})
        self.open("#/missions")
        self.page.keyboard.press("Control+k")
        self.page.locator("#palette-input").fill("shared")
        option = self.page.locator("#palette-list [role=option]").filter(has_text="Shared")
        expect(option).to_contain_text("No project")
        option.click()
        dlg = self.page.locator("#dlg-memory")
        expect(dlg).to_be_visible()
        expect(dlg).to_contain_text("<i>Shared</i> rule")
        expect(dlg).to_contain_text("Never <b>force</b> push")
        expect(dlg).to_contain_text("git")
        self.assertEqual(dlg.locator("#memory-read i, #memory-read b").count(), 0)
        expect(dlg.locator("form")).to_be_hidden()
        self.assertEqual(self.page.evaluate("location.hash"), "#/missions")
        self.assertEqual(self.posts, [])
        self.page.keyboard.press("Escape")
        expect(dlg).not_to_be_visible()

    def test_quick_jump_adds_unscoped_memory(self):
        self.open("#/missions")
        self.page.keyboard.press("Control+k")
        self.page.locator("#palette-input").fill("add to memory")
        self.page.get_by_role("option", name=re.compile("Add to memory")).click()
        dlg = self.page.locator("#dlg-memory")
        form = dlg.locator("form")
        expect(form).to_be_visible()
        form.get_by_label("Title").fill("Release rule")
        form.get_by_label("Body").fill("Tag before shipping")
        form.get_by_label("Tags").fill("release")
        form.get_by_role("button", name="Add to memory", exact=True).click()
        self.page.wait_for_function("() => !document.querySelector('#dlg-memory').open")
        self.assertEqual(self.bodies["/api/knowledge"], {"title": "Release rule", "body": "Tag before shipping", "tags": "release"})
        self.assertNotIn("workspace", self.bodies["/api/knowledge"])

    def test_posts_without_a_project_keep_their_post_action(self):
        self.open("#/missions")
        legacy = self.page.locator("#legacy-posts")
        legacy.locator("summary").first.click()
        legacy.get_by_text("Post without a project").click()
        form = self.page.locator("#unscoped-post-form")
        form.get_by_label("Subject").fill("Team note")
        form.get_by_label("Message").fill("Standup moved")
        form.get_by_role("button", name="Post", exact=True).click()
        self.page.wait_for_timeout(300)
        self.assertEqual(self.bodies["/api/mail"], {"subject": "Team note", "body": "Standup moved"})
        self.assertIsNone(re.search(r"post to board|board posts?", self.page.locator("#view-missions").inner_text(), re.I))

    def test_progress_uses_only_the_missions_own_report(self):
        self.desk["workflows"] = [{"id": "wf9", "name": "Other flow", "steps": [{"id": "x", "state": "done"}, {"id": "y", "state": "done"}]}]
        self.desk["workflow_runs"] = [{"id": "run9", "workflow": "wf9", "task_id": 23, "steps": [{"id": "x", "state": "done"}, {"id": "y", "state": "done"}]}]
        self.open("#/missions")
        quiet = self.page.locator("#work-board .tchip", has_text="T-23").get_by_role("progressbar")
        self.assertIsNone(quiet.get_attribute("aria-valuenow"))
        own = self.page.locator("#work-board .tchip", has_text="T-22").get_by_role("progressbar")
        expect(own).to_have_attribute("aria-valuenow", "50")

    def test_progress_ignores_another_mission_and_earlier_reports(self):
        wf = {"phases": [{"id": "p", "title": "Build"}], "steps": [{"id": "a", "phaseId": "p", "state": "done"}]}
        self.desk["sessions"] += [
            {"id": "w3", "agent_id": "writer", "state": "running", "name": "T-28 Moved", "task_id": 30, "workflow": wf},
            {"id": "w4", "agent_id": "writer", "state": "running", "name": "T-29 Earlier", "task_id": 29,
             "workflow": {"workflow": None, "earlier": [wf]}},
        ]
        self.desk["tasks"] += [
            {"id": 28, "code": "T-28", "title": "Moved on", "status": "active", "owner_session": "w3", "workspace": "C:\\w"},
            {"id": 29, "code": "T-29", "title": "Old report", "status": "active", "owner_session": "w4", "workspace": "C:\\w"},
        ]
        self.open("#/missions")
        for code in ("T-28", "T-29"):
            bar = self.page.locator("#work-board .tchip", has_text=code).get_by_role("progressbar")
            expect(bar).to_have_count(1)
            self.assertIsNone(bar.get_attribute("aria-valuenow"), code)


class ConversationHistoryRefreshTests(WorkbenchHarness):
    """The history is a bounded, read-only directory that re-reads its first page whenever it is entered."""

    def setUp(self):
        super().setUp()
        self.desk["workspaces"].append({"id": 2, "name": "Other", "path": "C:\\other"})
        self.rows = [{"id": f"c{i}", "name": f"Chat {i}", "state": "stopped", "workspace": "C:\\w"} for i in range(5, 0, -1)]
        self.rows.append({"id": "o1", "name": "Elsewhere 1", "state": "stopped", "workspace": "C:\\other"})
        self.requests = []
        self.fail_next = 0
        self.hold = None
        self.held = []
        self.page.route("**/api/conversations**", self.serve)

    def serve(self, route):
        query = parse_qs(urlsplit(route.request.url).query)
        workspace = (query.get("workspace") or [""])[0]
        before = (query.get("before") or [None])[0]
        self.requests.append({"workspace": workspace, "before": before})
        if self.fail_next:
            self.fail_next -= 1
            route.fulfill(status=503, json={"error": {"code": "DOWN", "message": "History is offline."}})
            return
        if self.hold and self.hold(workspace):
            self.held.append((route, workspace, before))
            return
        route.fulfill(json=self.answer(workspace, before))

    def answer(self, workspace, before):
        rows = [r for r in self.rows if not workspace or r["workspace"] == workspace]
        if before:
            rows = rows[[r["id"] for r in rows].index(before) + 1:]
        page = rows[:2]
        return {"conversations": page, "next": page[-1]["id"] if len(rows) > 2 else None}

    def ids(self):
        return self.page.evaluate("() => [...document.querySelectorAll('#conversation-directory a')].map(a => a.getAttribute('href').split('/').pop())")

    def history(self):
        self.open("#/missions")
        self.page.get_by_role("tab", name="Conversations").click()
        expect(self.page.locator("#conversation-directory")).to_contain_text("Chat 5")

    def leave_and_return(self):
        self.page.evaluate("location.hash = '#/inbox'")
        expect(self.page.locator("#view-inbox")).to_be_visible()
        self.page.evaluate("location.hash = '#/missions'")

    def test_new_stopped_conversation_appears_on_return_without_reload(self):
        self.history()
        self.rows.insert(0, {"id": "new", "name": "Fresh stopped", "state": "stopped", "workspace": "C:\\w"})
        self.leave_and_return()
        history = self.page.locator("#conversation-directory")
        expect(history.get_by_role("link", name=re.compile("Fresh stopped"))).to_be_visible()
        self.assertEqual(self.ids()[:2], ["new", "c5"])
        self.assertNotIn("o1", self.ids())
        self.assertEqual(self.posts, [])

    def test_new_row_after_older_pages_keeps_order_unique_ids_and_a_valid_cursor(self):
        self.history()
        self.page.get_by_role("button", name="Load older conversations").click()
        expect(self.page.locator("#conversation-directory")).to_contain_text("Chat 3")
        self.rows.insert(0, {"id": "new", "name": "Fresh stopped", "state": "stopped", "workspace": "C:\\w"})
        self.leave_and_return()
        expect(self.page.get_by_role("link", name=re.compile("Fresh stopped"))).to_be_visible()
        self.page.get_by_role("button", name="Load older conversations").click()
        expect(self.page.get_by_role("link", name=re.compile("Chat 3"))).to_be_visible()
        self.page.get_by_role("button", name="Load older conversations").click()
        expect(self.page.get_by_role("link", name=re.compile("Chat 1"))).to_be_visible()
        ids = self.ids()
        self.assertEqual(ids, ["new", "c5", "c4", "c3", "c2", "c1"])
        self.assertEqual(len(ids), len(set(ids)))
        cursors = [r["before"] for r in self.requests]
        self.assertEqual(cursors, [None, "c4", None, "c5", "c3"])
        self.assertEqual(self.posts, [])

    def test_known_lifecycle_change_refreshes_without_leaving(self):
        self.history()
        count = len(self.requests)
        self.rows.insert(0, {"id": "new", "name": "Fresh stopped", "state": "stopped", "workspace": "C:\\w"})
        self.desk["sessions"].append({"id": "w9", "agent_id": "writer", "state": "running", "name": "Live one", "workspace": "C:\\w"})
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        expect(self.page.get_by_role("link", name=re.compile("Fresh stopped"))).to_be_visible()
        self.assertEqual(len(self.requests), count + 1)
        self.desk["settings"]["product_name"] = "Second desk render"
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        expect(self.page.locator(".brand-name")).to_have_text("Second desk render")
        self.assertEqual(len(self.requests), count + 1)

    def test_an_old_scope_answer_cannot_overwrite_a_new_scope(self):
        self.hold = lambda workspace: workspace == ""
        self.open("#/missions")
        self.page.get_by_role("tab", name="Conversations").click()
        while not self.held:
            self.page.wait_for_timeout(50)
        self.page.locator("#project-filter").select_option("C:\\other")
        expect(self.page.locator("#conversation-directory")).to_contain_text("Elsewhere 1")
        route, workspace, before = self.held.pop()
        route.fulfill(json=self.answer(workspace, before))
        self.page.wait_for_timeout(300)
        self.assertEqual(self.ids(), ["o1"])
        self.assertNotIn("c5", self.ids())

    def test_failed_first_page_and_failed_refresh_can_retry(self):
        self.fail_next = 1
        self.open("#/missions")
        self.page.get_by_role("tab", name="Conversations").click()
        expect(self.page.get_by_role("alert").filter(has_text="History is offline.")).to_be_visible()
        expect(self.page.locator("#conversation-directory")).not_to_contain_text("No conversations in this project scope.")
        self.page.get_by_role("button", name="Retry history").click()
        expect(self.page.locator("#conversation-directory")).to_contain_text("Chat 5")
        self.fail_next = 1
        self.leave_and_return()
        expect(self.page.get_by_role("alert").filter(has_text="History is offline.")).to_be_visible()
        self.assertEqual(self.ids()[:1], ["c5"])
        self.page.get_by_role("button", name="Retry history").click()
        expect(self.page.get_by_role("alert")).to_have_count(0)
        self.assertEqual(self.posts, [])


class LegacyDraftTests(WorkbenchHarness):
    def setUp(self):
        super().setUp()
        self.text = "Private <em>note</em>\n@Writer "
        self.refs = [{"kind": "agent", "id": "writer", "label": "Writer",
                      "start": self.text.index("@"), "end": len(self.text) - 1}]
        self.key = "krino.drafts.v1"
        self.review = self.page.get_by_role("button", name="Review earlier drafts", exact=True)
        self.copy = self.page.get_by_role("button", name="Copy text", exact=True)

    def seed(self, source="msg:former", extra=None, first_home=False):
        if first_home:
            self.desk["assistant"]["session_id"] = None
            self.desk["sessions"].clear()
        self.records = {source: {"v": self.text, "t": 1},
                        "composer-refs:" + source: {"v": self.refs, "t": 1}, **(extra or {})}
        self.page.add_init_script("if (!sessionStorage.seeded) { sessionStorage.seeded='1'; "
                                  f"localStorage.setItem('krino.drafts.v1',{json.dumps(json.dumps(self.records))}); }}")
        self.open("#/assistant")
        self.ta = self.page.locator("#ask-input" if first_home else "#sv-msg")
        expect(self.ta).to_be_visible()

    def scoped(self):
        return self.page.evaluate("Object.entries(localStorage).filter(([k])=>k.startsWith('krino.message-draft.'))")

    def assert_private(self):
        self.assertNotIn(self.text, self.page.locator("body").text_content())
        for value in self.page.locator("textarea").evaluate_all("(xs)=>xs.map(x=>x.value)"):
            self.assertNotIn(self.text, value)

    def assert_original(self):
        self.assertEqual(self.page.evaluate("(k)=>JSON.parse(localStorage.getItem(k))", self.key), self.records)
        self.assertEqual([path for _, path in self.posts if path.endswith("/message")], [])

    def check_copy(self, source, first_home=False, extra=None):
        self.seed(source, extra, first_home)
        self.assert_private()
        self.assertEqual(self.scoped(), [])
        self.assert_original()
        expect(self.page.get_by_text("different connection", exact=False).filter(visible=True)).to_be_visible()
        self.review.click()
        expect(self.page.get_by_label("Earlier draft text")).to_have_value(self.text)
        expect(self.page.locator("em", has_text="note")).to_have_count(0)
        expect(self.page.get_by_text("Agent: Writer (writer)", exact=True)).to_be_visible()
        self.page.evaluate("""Object.defineProperty(navigator.clipboard, 'writeText',
          {value: async text => { window.copiedText = text; }})""")
        self.assertEqual(self.scoped(), [])
        self.copy.click()
        self.assertEqual(self.page.evaluate("window.copiedText"), self.text)
        expect(self.ta).to_have_value("")
        self.assertEqual(self.scoped(), [])
        self.page.reload()
        expect(self.ta).to_have_value("")
        self.assert_private()
        expect(self.copy).to_have_count(0)
        self.assert_original()

    def test_old_ask_copies_text_only_after_review(self):
        self.check_copy("ask", first_home=True)

    def test_old_inbox_message_form_text_is_only_copied_after_review(self):
        self.check_copy("settled:s2:send-back")

    def test_negative_reference_end_keeps_malformed_source_but_only_healthy_draft_is_readable(self):
        extra = {"msg:bad": {"v": "@Writer ", "t": 1},
                 "composer-refs:msg:bad": {"v": [{**self.refs[0], "start": 0, "end": -1}], "t": 1}}
        self.seed(extra=extra)
        self.review.click()
        expect(self.page.get_by_label("Earlier draft text")).to_have_count(1)
        expect(self.page.get_by_label("Earlier draft text")).to_have_value(self.text)
        expect(self.page.get_by_text("Some earlier drafts could not be read. They were kept.")).to_be_visible()
        self.page.evaluate("""Object.defineProperty(navigator.clipboard, 'writeText',
          {value: async text => { window.copiedText = text; }})""")
        self.copy.click()
        self.assertEqual(self.page.evaluate("window.copiedText"), self.text)
        expect(self.ta).to_have_value("")
        self.assertEqual(self.scoped(), [])
        self.assert_original()

    def test_old_conversation_and_refs_survive_age_pruning_and_malformed_neighbors(self):
        self.check_copy("msg:former", extra={"msg:broken": None, "msg:bad-refs": {"v": "broken", "t": 1},
                                             "composer-refs:msg:bad-refs": {"v": [None], "t": 1}})

    def test_target_and_connection_switch_each_revoke_review(self):
        self.seed()
        self.review.click()
        self.desk["sessions"].append({"id": "other", "state": "idle", "name": "Other"})
        self.page.evaluate("location.hash='#/session/other'")
        expect(self.review).to_be_visible()
        self.assert_private()
        self.review.click()
        self.page.evaluate("location.hash='token=another-operator'")
        expect(self.page.locator("#view-home")).to_be_visible()
        self.assert_private()
        self.open("#/assistant")
        expect(self.review).to_be_visible()
        self.assert_private()
        expect(self.copy).to_have_count(0)
        self.assertEqual(self.scoped(), [])
        self.assert_original()

    def test_other_tabs_ordinary_text_and_refs_survive_interleaved_copy(self):
        self.seed()
        other = self.context.new_page()
        other.route("**/*", self.route)
        other.goto(self.page.url)
        editor = other.locator("#sv-msg")
        expect(editor).to_be_visible()
        self.review.click()
        # Pause the old implementation at its final text write, or the read-only one at
        # the clipboard, while a second real page edits through the ordinary mention picker.
        held = []
        self.page.route("**/copy-barrier", lambda route: held.append(route))
        self.page.evaluate("""() => {
          const pause = () => { const r = new XMLHttpRequest();
            r.open('GET','/copy-barrier',false); r.send(); };
          const set = Storage.prototype.setItem;
          Storage.prototype.setItem = function(k,v) {
            if (k.startsWith('krino.message-draft.') && k.endsWith('.msg:asst')) pause();
            return set.call(this,k,v);
          };
          Object.defineProperty(navigator.clipboard,'writeText',{value: async text => {
            pause(); window.copiedText = text;
          }});
        }""")
        with self.page.expect_request("**/copy-barrier"):
            self.page.get_by_role("button", name=re.compile("^Copy (text|to this draft)$")).evaluate(
                "button => { setTimeout(()=>button.click(),0); }")
        try:
            editor.fill("Independent @Ass")
            other.locator("#sv-msg-mention-list [role=option]").click()
            own_text = "Independent @Assistant "
            own_refs = [{"kind": "agent", "id": "assistant", "label": "Assistant",
                         "start": 12, "end": 22}]
            expect(editor).to_have_value(own_text)
            expect(other.locator(".composer-chip:visible")).to_have_text("Agent: Assistant")
            stored = other.evaluate("""async () => { const {getDraft} = await import('/ui/modules/core.js');
              return [getDraft('msg:asst'),getDraft('composer-refs:msg:asst')]; }""")
            self.assertEqual(stored, [own_text, own_refs])
        finally:
            held.pop().fulfill(status=200, body="")
        expect(editor).to_have_value(own_text)
        expect(other.locator(".composer-chip:visible")).to_have_text("Agent: Assistant")
        expect(self.ta).to_have_value("")
        self.assertEqual(self.page.evaluate("window.copiedText"), self.text)
        # A fresh document checks the persisted pair, not the paused renderer's storage cache.
        self.page.reload()
        expect(self.ta).to_have_value(own_text)
        scoped = [(key.split(".", 3)[-1], json.loads(value)) for key, value in self.scoped()]
        self.assertEqual(dict(scoped), {"msg:asst": own_text, "composer-refs:msg:asst": own_refs})
        self.assert_original()

    def test_first_home_target_changes_without_navigation_revoke_review(self):
        self.seed(first_home=True)
        self.review.click()
        self.desk["assistant"]["session_id"] = "new"
        self.desk["sessions"].append({"id": "new", "agent_id": "assistant", "state": "idle"})
        self.page.evaluate("import('/ui/modules/core.js').then(m=>m.poll())")
        expect(self.page.locator("#sv-msg")).to_be_visible()
        self.assert_private()
        self.assertEqual(self.scoped(), [])
        self.assert_original()

    def test_failed_clipboard_keeps_exact_selectable_text_and_nonempty_draft(self):
        self.seed()
        self.ta.fill("Keep my draft")
        before = self.scoped()
        self.review.click()
        self.page.evaluate("""Object.defineProperty(navigator.clipboard, 'writeText',
          {value: async () => { throw Error('Unavailable'); }})""")
        self.copy.click()
        expect(self.page.get_by_text("Could not copy", exact=False)).to_be_visible()
        selected = self.page.get_by_label("Earlier draft text").evaluate("""el => {
          el.select(); return el.value.slice(el.selectionStart,el.selectionEnd);
        }""")
        self.assertEqual(selected, self.text)
        expect(self.ta).to_have_value("Keep my draft")
        self.assertEqual(self.scoped(), before)
        self.assert_original()


class MissionMessageTests(WorkbenchHarness):
    def setUp(self):
        super().setUp()
        self.worker = {"id": "worker", "state": "running", "task_id": 7, "name": "T-7 Seven",
                       "agent_id": "writer", "queued_messages": [{"id": "q", "text": "wait"}],
                       "workflow": {"workflowId": "p", "title": "Painting", "state": "active",
                                    "phases": [{"id": "paint", "title": "Paint"}], "steps": [],
                                    "ticket": {"label": "Ticket", "url": "https://example.com/t"},
                                    "branch": "blue"}}
        self.desk["sessions"].append(self.worker)
        self.desk["sessions"][0].update(state="idle", runs=1)
        self.desk["tasks"][0].update(owner_session="worker", done_when="Paint is dry")
        self.path = "/api/sessions/worker/message"
        self.page.clock.install()
        self.open("#/session/worker")

    def send(self):
        self.page.locator("#sv-msg").fill("Paint it blue")
        with self.page.expect_response("**/message"):
            self.page.locator("#sv-send").click()

    def test_send_undo_restores_text_and_sends_nothing(self):
        self.send()
        self.page.locator("#sv-msg").fill("Keep this draft")
        self.page.get_by_role("button", name="Undo", exact=True).click()
        self.page.clock.fast_forward(5100)
        text = self.page.locator("#sv-msg").input_value()
        self.assertIn("Paint it blue", text)
        self.assertIn("Keep this draft", text)
        self.assertEqual(next(iter(self.pending_sends.values()))["status"], "cancelled")

    def test_send_posts_once_after_five_seconds(self):
        self.send()
        self.page.clock.fast_forward(4700)
        self.assertEqual(next(iter(self.pending_sends.values()))["status"], "pending")
        with self.page.expect_response("**/api/message-intents/*"):
            self.page.clock.fast_forward(400)
        self.assertTrue(self.bodies[self.path]["request_id"])
        self.assertEqual(self.posts.count(("POST", self.path)), 1)

    def test_fast_browser_clock_allows_undo_before_and_after_reload(self):
        self.server_skew_ms = -12000
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        self.send()
        undo = self.page.get_by_role("button", name="Undo", exact=True)
        expect(undo).to_be_visible(timeout=1000)
        self.hold_desk_once = True
        with self.page.expect_request("**/api/desk"):
            self.page.reload()
        try:
            expect(undo).to_be_visible(timeout=1000)
            self.assertIsNone(self.page.evaluate("import('/ui/modules/core.js').then(m => m.store.desk)"))
        finally:
            held, snapshot = self.held_desk_routes.pop()
            with self.page.expect_response("**/api/desk") as response:
                held.fulfill(json=snapshot)
            response.value.finished()
        undo.click()
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0)
        self.assertEqual(next(iter(self.pending_sends.values()))["status"], "cancelled")

    def test_slow_browser_clock_hides_expired_undo_even_while_dispatch_is_pending(self):
        self.server_skew_ms = 12000
        self.page.clock.pause_at(self.page.evaluate("new Date(Date.now()+1000).toISOString()"))
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        self.send()
        undo = self.page.get_by_role("button", name="Undo", exact=True)
        expect(undo).to_be_visible()
        row, = self.pending_sends.values()
        def delayed_dispatch(route):
            route.fulfill(json={**row, "server_now": self.server_ms(route.request)})
        self.page.route("**/api/message-intents/*", delayed_dispatch)
        self.page.clock.fast_forward(5100)
        expect(undo).to_have_count(0, timeout=1000)
        with self.page.expect_response("**/api/message-intents/*"):
            self.page.reload()
        expect(self.page.locator("#pending-sends")).to_contain_text("Waiting for send confirmation")
        expect(undo).to_have_count(0)

    def test_delayed_status_keeps_its_reported_remaining_undo_interval(self):
        self.page.clock.pause_at(self.page.evaluate("new Date(Date.now()+1000).toISOString()"))
        self.send()
        row, = self.pending_sends.values()
        status = []
        def delayed_status(route):
            if not status:
                status.append(route)
            else:
                route.fulfill(json={**row, "server_now": row["deadline"], "remaining_ms": 0})
        self.page.route("**/api/message-intents/*", delayed_status)
        self.hold_desk_once = True
        with self.page.expect_request("**/api/message-intents/*"):
            self.page.reload()
        try:
            self.page.clock.fast_forward(4000)
            with self.page.expect_response("**/api/message-intents/*"):
                status[0].fulfill(json={**row, "server_now": row["deadline"] - 1000, "remaining_ms": 1000})
            undo = self.page.get_by_role("button", name="Undo", exact=True)
            expect(undo).to_be_visible(timeout=1000)
            self.assertIsNone(self.page.evaluate("import('/ui/modules/core.js').then(m => m.store.desk)"))
            expect(self.page.locator("#pending-sends")).not_to_contain_text("in five seconds")
            self.page.clock.fast_forward(999)
            expect(undo).to_be_visible()
            with self.page.expect_response("**/api/message-intents/*"):
                self.page.clock.fast_forward(1)
            expect(undo).to_have_count(0)
        finally:
            held, snapshot = self.held_desk_routes.pop()
            with self.page.expect_response("**/api/desk") as desk:
                held.fulfill(json=snapshot)
            desk.value.finished()
        self.assertEqual(self.posts.count(("POST", self.path)), 1)

    def check_failed_put_back(self, suffix, accepted=False, edit=None):
        self.api_errors[self.path] = (503, "unreachable", "Response lost")
        ta = self.page.locator("#sv-msg")
        ta.fill("Original " + ("note" if edit else "x" * 16000) + "\nAsk @Ass")
        self.page.locator("#sv-msg-mention-list [data-id=assistant]").click()
        raw = ta.input_value()
        self.page.locator("#sv-send").click()
        put_back = self.page.get_by_role("button", name="Put back in the message box")
        expect(put_back).to_be_visible()
        first = self.bodies[self.path].copy()
        if edit == "unlink":
            ta.fill("Later note")
        else:
            ta.fill("Later @W")
            self.page.locator("#sv-msg-mention-list [data-kind=project]").click()
        later = ta.input_value()
        refuse_write = """suffix => { const set = Storage.prototype.setItem;
          Storage.prototype.setItem = function(k,v) {
            if (k.startsWith('krino.message-draft.') && k.endsWith(suffix)) {
              window.failedDestination = k; throw new DOMException('Draft full','QuotaExceededError');
            } return set.call(this,k,v);
          }; }"""
        self.page.evaluate(refuse_write, suffix)
        put_back.click()
        self.page.wait_for_function("() => !!window.failedDestination")
        expect(put_back).to_be_visible()
        if accepted:
            self.pending_sends[first["request_id"]] = {"request_id": first["request_id"], "session_id": "worker",
                "status": "sent", "delivery": "next_tool_result"}
        self.page.reload()
        expect(put_back).to_be_visible()
        record = self.page.evaluate("""() => JSON.parse(localStorage[
          Object.keys(localStorage).find(k => k.startsWith('krino.pending-message.'))])""")
        self.assertEqual((record["id"], record["text"], record["raw"]), (first["request_id"], first["text"], raw))
        self.assertEqual(record["refs"][0]["id"], "assistant")
        expected = raw + "\n" + later
        refs = ["agent:assistant", "project:1"]
        if edit == "empty":
            ta.fill("")
            self.page.evaluate("""() => navigator.locks.request(Object.keys(localStorage)
              .find(k => k.startsWith('krino.pending-message.')), () => {})""")
            self.page.reload()
            expect(ta).to_have_value("")
            ta.fill("Instead @Ship")
            self.page.locator("#sv-msg-mention-list [data-kind=workflow]").click()
            expected = ta.input_value()
            refs = ["workflow:wf1"]
        elif edit == "unlink":
            self.page.locator("[data-composer-refs='sv-msg'] [data-id='assistant'] button").click()
            ta.fill(expected)  # Same visible words, now without a selected reference.
            refs = []
            self.page.reload()
        elif edit:
            expect(ta).to_have_value(expected)
            self.page.evaluate(refuse_write, suffix)
            expected = "o" + expected[1:]
            ta.fill(expected)
            expected += "now "
            ta.fill(expected)
            self.page.reload()
            expect(self.page.locator("[data-composer-refs='sv-msg'] [data-reference]")).to_have_count(2)
            self.page.evaluate(refuse_write, suffix)
            ta.press("Control+Home")
            self.page.keyboard.insert_text("Correction: ")
            ta.press("Control+End")
            self.page.keyboard.insert_text("plus @Ship")
            self.page.locator("#sv-msg-mention-list [data-kind=workflow]").click()
            expected = "Correction: " + expected + "plus @Ship it "
            refs.append("workflow:wf1")
            expect(ta).to_have_value(expected)
            self.page.reload()
        put_back.click()
        expect(ta).to_have_value(expected)
        self.page.reload()
        expect(ta).to_have_value(expected)
        expect(self.page.locator("[data-composer-refs='sv-msg'] [data-reference]")).to_have_count(len(refs))
        for ref in refs:
            expect(self.page.locator(f"[data-composer-refs='sv-msg'] [data-reference='{ref}']")).to_be_visible()
        expect(put_back).to_have_count(0)
        self.assertEqual(self.posts.count(("POST", self.path)), 1)

    def test_put_back_text_write_failure_stays_recoverable_after_reload(self):
        self.check_failed_put_back(".msg:worker")

    def test_put_back_reference_write_failure_stays_recoverable_after_reload(self):
        self.check_failed_put_back(".composer-refs:msg:worker", accepted=True)

    def test_partial_put_back_replay_preserves_edits_and_reference_positions(self):
        self.check_failed_put_back(".composer-refs:msg:worker", edit="insert")

    def test_partial_put_back_does_not_relink_an_explicitly_removed_reference(self):
        self.check_failed_put_back(".composer-refs:msg:worker", edit="unlink")

    def test_partial_put_back_empty_text_reloads_new_reference_without_duplicate_send(self):
        self.check_failed_put_back(".composer-refs:msg:worker", edit="empty")

    def test_agent_card_preserves_multiline_text_and_reference_ids_through_undo(self):
        ta = self.page.locator("#sv-msg")
        ta.fill("First line\nSecond @Ass")
        self.page.locator("#sv-msg-mention-list [data-id=assistant]").click()
        raw = ta.input_value()
        self.page.evaluate("location.hash='#/missions'")
        self.page.get_by_role("tab", name="Conversations").click()
        card = self.page.locator("#agents-list article.agent").filter(has_text="Seven")
        card.get_by_role("button", name="Message", exact=True).click()
        inline = card.locator("[data-msg-for='worker']")
        expect(inline).to_have_attribute("placeholder", "Message for the next turn")
        expect(inline).to_have_value(raw)
        expect(card.locator("[data-reference='agent:assistant']")).to_be_visible()
        inline.press("End")
        inline.press("Shift+Enter")
        inline.press_sequentially("Also @W")
        card.locator("[role=option][data-kind=project]").click()
        submitted = inline.input_value()
        card.get_by_role("button", name="Send", exact=True).click()
        self.page.get_by_role("button", name="Undo", exact=True).click()
        expect(inline).to_be_visible()
        expect(inline).to_have_value(submitted)
        for ref in ["agent:assistant", "project:1"]:
            expect(card.locator(f"[data-reference='{ref}']")).to_be_visible()
        self.assertEqual(self.bodies[self.path]["text"],
                         submitted.strip() + '\n\nReferences: agent:assistant "Assistant", project:1 "W"')
        self.assertEqual(next(iter(self.pending_sends.values()))["status"], "cancelled")

    def test_closing_during_undo_leaves_both_large_messages_with_the_server(self):
        for i in range(2):
            text = str(i) + "世界" * 16000
            self.page.locator("#sv-msg").fill(text)
            with self.page.expect_response("**" + self.path):
                self.page.locator("#sv-send").click()
            expect(self.page.get_by_role("button", name="Undo", exact=True)).to_have_count(i + 1)
            self.assertEqual(self.bodies[self.path]["text"], text)
        self.page.close()
        self.assertEqual(len(self.pending_sends), 2)
        self.assertEqual(self.posts.count(("POST", self.path)), 2)
        self.assertNotIn(("POST", "/api/assistant/message"), self.posts)

    def test_timer_keeps_the_historical_assistant_target(self):
        self.desk["assistant"]["history"] = [{"session_id": "old", "created_at": STAMP}]
        self.desk["sessions"].append({"id": "old", "agent_id": "assistant", "state": "idle", "name": "Earlier"})
        self.desk["settings"]["assistant_name"] = "Friday"
        self.page.reload()
        self.page.evaluate("location.hash='#/session/old'")
        expect(self.page.locator("#sv-head h1")).to_have_text("Friday")
        self.send()
        self.page.evaluate("location.hash='#/assistant'")
        expect(self.page.locator("#sv-msg")).to_have_value("")
        self.assertEqual(self.posts.count(("POST", "/api/sessions/old/message")), 1)
        self.assertNotIn(("POST", "/api/assistant/message"), self.posts)

    def test_retry_after_reload_preserves_identity(self):
        self.api_errors[self.path] = (503, "unreachable", "Response lost")
        self.send()
        original = self.bodies[self.path].copy()
        self.assertTrue(original["request_id"])
        del self.api_errors[self.path]
        self.page.reload()
        with self.page.expect_response("**" + self.path):
            self.page.get_by_role("button", name="Retry send").click()
        self.assertEqual(self.bodies[self.path], original)

    def test_connection_switch_while_lock_query_is_pending_never_reveals_old_text(self):
        self.api_errors[self.path] = (503, "unreachable", "Response lost")
        self.send()
        self.page.add_init_script("""Object.defineProperty(navigator.locks, 'query', {value: () =>
          new Promise(resolve => { window.finishOldQuery = () => resolve({held:[]}); })});""")
        self.page.reload()
        self.page.wait_for_function("() => !!window.finishOldQuery")
        self.page.evaluate("location.hash='token=another-operator'")
        expect(self.page.locator("#toasts")).to_contain_text("another connection")
        self.page.evaluate("window.finishOldQuery()")
        expect(self.page.locator("#pending-sends")).not_to_contain_text("Paint it blue")
        expect(self.page.locator("#pending-sends button")).to_have_count(0)
        self.page.evaluate("location.hash='/session/worker'")
        expect(self.page.locator("#sv-msg")).to_have_value("")

    def test_bad_record_does_not_block_another_message(self):
        self.api_errors[self.path] = (503, "unreachable", "Response lost")
        self.send()
        self.page.evaluate("""() => { const key = Object.keys(localStorage).find(k=>k.startsWith('krino.pending-message.'));
          localStorage.setItem(key.slice(0,key.lastIndexOf('.')+1)+'bad','{broken'); }""")
        self.page.reload()
        expect(self.page.locator("#toasts")).to_contain_text("could not be read")
        expect(self.page.get_by_role("button", name="Retry send")).to_be_visible()
        del self.api_errors[self.path]
        self.page.locator("#sv-msg").fill("Independent message")
        self.page.locator("#sv-send").click()
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        self.assertEqual(self.bodies[self.path]["text"], "Independent message")

    def test_fresh_waits_for_pending_send(self):
        self.page.evaluate("location.hash='#/assistant'")
        expect(self.page.locator("#sv-msg")).to_have_attribute("placeholder", "Ask Assistant…")
        self.send()
        self.page.get_by_label("More actions").click()
        expect(self.page.get_by_role("button", name="Start a fresh conversation")).to_be_disabled()

    def test_permanent_refusal_restores_text_and_unblocks_fresh(self):
        self.desk["needs_you"] = []
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        self.page.evaluate("location.hash='#/assistant'")
        expect(self.page.locator("#sv-msg")).to_have_attribute("placeholder", "Ask Assistant…")
        path = "/api/assistant/message"
        self.api_errors[path] = (409, "ASSISTANT_DISABLED", "Assistant is disabled")
        self.send()
        expect(self.page.locator("#sv-msg")).to_have_value("Paint it blue")
        self.page.get_by_label("More actions").click()
        expect(self.page.get_by_role("button", name="Start a fresh conversation")).to_be_enabled()
        expect(self.page.get_by_role("button", name="Retry send")).to_have_count(0)

    def test_put_back_after_uncertain_send_reuses_original_identity(self):
        self.api_errors[self.path] = (503, "unreachable", "Response lost")
        self.send()
        first = self.bodies[self.path].copy()
        self.page.evaluate("location.hash='#/assistant'")
        self.page.locator("#sv-msg").fill("Keep Home draft")
        self.page.get_by_role("button", name="Put back in the message box").click()
        expect(self.page.locator("#sv-msg")).to_have_value("Keep Home draft")
        self.page.evaluate("location.hash='#/session/worker'")
        expect(self.page.locator("#sv-msg")).to_have_value("Paint it blue")
        self.page.reload()
        expect(self.page.locator("#sv-msg")).to_have_value("Paint it blue")
        expect(self.page.get_by_role("button", name="Retry send")).to_have_count(0)
        del self.api_errors[self.path]
        with self.page.expect_response("**" + self.path):
            self.page.locator("#sv-send").click()
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        self.assertEqual(self.bodies[self.path], first)

    def test_other_tab_cannot_put_back_an_active_send(self):
        self.page.clock.pause_at(self.page.evaluate("new Date(Date.now()+1000).toISOString()"))
        self.send()
        other = self.context.new_page()
        other.route("**/*", self.route)
        other.goto(self.page.url)
        expect(other.locator("#pending-sends")).to_contain_text("another tab",ignore_case=True)
        expect(other.locator("#pending-sends button:enabled")).to_have_count(0)
        expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
        self.page.get_by_role("button", name="Undo", exact=True).click()
        expect(other.get_by_role("button", name="Put back in the message box")).to_have_count(0)
        expect(other.locator("#pending-sends .toast")).to_have_count(0)
        self.assertEqual(self.page.locator("#sv-msg").input_value().count("Paint it blue"), 1)
        self.assertEqual(next(iter(self.pending_sends.values()))["status"], "cancelled")

    def post_draft(self, text):
        self.page.locator("#sv-msg").fill(text)
        with self.page.expect_response("**" + self.path):
            self.page.locator("#sv-send").click()
        if self.path not in self.api_errors:
            expect(self.page.get_by_role("button", name="Undo", exact=True)).to_be_visible()
            with self.page.expect_response("**/api/message-intents/*"):
                self.page.clock.fast_forward(5100)
        return self.bodies[self.path]["request_id"]

    def recover_short_reply(self):
        self.api_errors[self.path] = (503, "unreachable", "Response lost")
        original = self.post_draft("yes")
        self.page.get_by_role("button", name="Put back in the message box").click()
        expect(self.page.locator("#sv-msg")).to_have_value("yes")
        del self.api_errors[self.path]
        return original

    def test_confirmed_edited_draft_retires_original_identity(self):
        first = self.recover_short_reply()
        edited = self.post_draft("yes, after review")
        self.assertNotEqual(first, edited)
        self.assertNotIn(self.post_draft("yes"), (first, edited))

    def test_clearing_recovered_draft_retires_original_identity(self):
        first = self.recover_short_reply()
        self.page.locator("#sv-msg").fill("")
        self.page.reload()
        expect(self.page.locator("#sv-msg")).to_have_value("")
        self.assertNotEqual(self.post_draft("yes"), first)

    def test_cancelled_mission_title_says_cancelled(self):
        self.desk["tasks"][0]["status"] = "cancelled"
        self.page.reload()
        expect(self.page.locator("#sv-head .sv-title .badge")).to_have_text("Cancelled")

    def test_queue_buttons_read_send_next_and_interrupt_and_send(self):
        name = "<b>" + "W" * 33 + "</b>"
        self.desk["agents"].append({"id": "writer", "name": name})
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.page.reload()
        caption = f"Waiting for {name}'s next step"
        tray = self.page.get_by_role("region", name=caption, exact=True)
        heading = tray.get_by_role("heading", name=caption, exact=True)
        expect(heading).to_be_visible()
        expect(heading.locator("b")).to_have_count(0)
        count = tray.locator(".queued-count")
        expect(count).to_have_text("1")
        self.assertLessEqual(heading.bounding_box()["x"] + heading.bounding_box()["width"],
                             count.bounding_box()["x"])
        self.assertLessEqual(count.bounding_box()["x"] + count.bounding_box()["width"], 390)
        for label in ("Send next", "Interrupt and send"):
            expect(tray.get_by_role("button", name=label, exact=True)).to_be_visible()

    def test_mission_page_right_column_is_progress_links_done_when(self):
        self.worker.update(model="quick")
        self.desk["tasks"][0]["model"] = "tier:fast"
        self.desk["tasks"][1]["parent_id"] = 7
        self.page.reload()
        side = self.page.locator(".sv-side")
        for title in ("Progress", "Links", "Done when", "Sub-missions"):
            expect(side.get_by_role("heading", name=title, exact=True)).to_be_visible()
        expect(side).to_contain_text("Paint is dry")
        expect(side.get_by_role("link", name="Ticket")).to_have_attribute("href", "https://example.com/t")
        tech = side.locator("details", has=self.page.get_by_text("Technical details", exact=True))
        expect(tech.locator("#sv-messages")).to_be_hidden()
        tech.locator("summary").first.click()
        expect(tech.locator("#sv-messages")).to_be_visible()
        self.page.locator("#sv-head").get_by_label("More actions").click()
        for label in ("Open in terminal", "Stop the current turn", "Cancel mission…"):
            expect(self.page.locator("#sv-head").get_by_role("button", name=label)).to_be_visible()
        expect(self.page.locator("#sv-head")).to_contain_text("quick (Fast)")
        self.assertEqual(self.overflow(), 0)
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.assertEqual(self.overflow(), 0)

    def test_progress_is_not_called_workflow(self):
        expect(self.page.locator("#sv-workflow").get_by_role("heading", name="Progress")).to_be_visible()
        self.assertEqual(self.page.locator("#sv-workflow [aria-label^='Workflow']").count(), 0)

    def test_mobile_conversation_and_composer_precede_progress(self):
        self.page.set_viewport_size({"width": 390, "height": 844})
        composer = self.page.locator("#sv-composer").bounding_box()
        progress = self.page.locator("#sv-workflow").bounding_box()
        self.assertLessEqual(composer["y"] + composer["height"], progress["y"])


TABS = ["Personalization", "Models", "CLIs", "Defaults", "Advanced"]
UNSET = "isn't set up. Set it in Settings → Models, or pick another model."


class ModelPickerTests(WorkbenchHarness):
    def setUp(self):
        super().setUp()
        self.desk["agents"].append({"id": "coder", "name": "Coder", "role": "Codes", "model": "tier:fast"})
        self.desk["settings"]["model_tiers"] = {"workhorse": "mai-code-2"}

    def new_mission(self):
        self.open()
        self.page.locator("#btn-new").click()
        return self.page.locator("#new-form .model-picker")

    def test_new_mission_unset_tier_warns_and_disables_start(self):
        picker = self.new_mission()
        self.page.locator("#nw-agent").select_option("assistant")
        expect(self.page.locator("#nw-start")).to_be_enabled()
        self.page.locator("#nw-more summary").click()
        picker.locator("select").select_option("tier:fast")
        expect(picker.get_by_role("status")).to_contain_text("Fast " + UNSET)
        expect(self.page.locator("#nw-start")).to_be_disabled()
        picker.locator("select").select_option("tier:workhorse")
        expect(picker.get_by_role("status")).to_contain_text("mai-code-2")
        expect(self.page.locator("#nw-start")).to_be_enabled()
        self.page.locator("#nw-brief").fill("Ship it")
        self.page.locator("#nw-start").click()
        self.assertEqual(self.bodies["/api/tasks"]["model"], "tier:workhorse")

    def test_new_mission_follows_the_agents_own_unset_tier(self):
        picker = self.new_mission()
        self.assertFalse(self.page.locator("#nw-more").evaluate("(d) => d.open"))
        self.page.locator("#nw-agent").select_option("coder")
        expect(picker).to_be_visible()
        expect(picker.get_by_role("status")).to_contain_text("Fast " + UNSET)
        expect(self.page.locator("#nw-agent-hint")).not_to_contain_text("tier:fast")
        expect(self.page.locator("#nw-start")).to_be_disabled()
        picker.locator("select").select_option("tier:workhorse")
        expect(self.page.locator("#nw-start")).to_be_enabled()

    def test_invalid_saved_choice_stays_visible_and_blocks_start(self):
        self.context.add_init_script(
            "localStorage.setItem('krino.compose.v2', JSON.stringify({brief: 'x', model: 'tier:turbo'}))")
        picker = self.new_mission()
        expect(picker.locator("select")).to_have_value("tier:turbo")
        expect(picker.locator("select option:checked")).to_contain_text("Unknown tier")
        expect(picker.get_by_role("status")).to_contain_text('Unknown model tier "turbo". Available tiers: fast, workhorse, frontier.')
        expect(self.page.locator("#nw-start")).to_be_disabled()
        picker.locator("select").select_option("")
        expect(self.page.locator("#nw-start")).to_be_enabled()

    def test_runtime_pill_resolves_unknown_tier_instead_of_showing_the_literal_tier(self):
        self.desk["sessions"][0]["model"] = "tier:turbo"
        self.open("#/session/asst")
        pills = self.page.locator("#sv-composer [data-runtime-pills]")
        expect(pills).not_to_contain_text("tier:turbo")
        expect(pills).to_contain_text("Unknown model tier")

    def test_model_picker_shows_resolved_model(self):
        self.open()
        self.page.evaluate(
            "import('/ui/modules/core.js').then((m) => document.body.append(m.modelPicker("
            "{value: 'tier:workhorse', agentModel: '', tiers: {workhorse: 'mai-code-2'}})))")
        picker = self.page.locator("body > .model-picker")
        expect(picker.locator("select option")).to_have_text([
            "Agent default", "Fast → not set up", "Workhorse → mai-code-2", "Frontier → not set up", "A specific model ID…"])
        expect(picker.locator("select")).to_have_value("tier:workhorse")
        expect(picker.get_by_role("status")).to_contain_text("Workhorse → mai-code-2")
        value = "document.querySelector('body > .model-picker').value"
        self.assertEqual(self.page.evaluate(value), "tier:workhorse")
        picker.locator("select").select_option("tier:frontier")
        self.assertEqual(self.page.evaluate(value), "tier:frontier")
        picker.locator("select").select_option("")
        self.assertEqual(self.page.evaluate(value), "")
        picker.locator("select").select_option(label="A specific model ID…")
        picker.get_by_label("Model ID").fill("gpt-x")
        self.assertEqual(self.page.evaluate(value), "gpt-x")
        expect(picker.get_by_role("status")).to_contain_text("gpt-x")

    def test_incomplete_specific_choice_survives_draft_restore(self):
        self.desk["settings"]["model_tiers"]["fast"] = "   "
        picker = self.new_mission()
        self.page.locator("#nw-more summary").click()
        self.page.locator("#nw-brief").fill("Talk it over")
        picker.locator("select").select_option(label="A specific model ID…")
        self.page.keyboard.press("Escape")
        self.page.locator("#btn-new").click()
        expect(picker.get_by_label("Model ID")).to_be_visible()
        expect(self.page.locator("#nw-start")).to_be_disabled()
        self.page.locator("#nw-board").click()
        expect(self.page.locator("#toasts")).to_contain_text("Enter a model ID")
        self.assertNotIn("/api/tasks", self.bodies)
        picker.locator("select").select_option("tier:fast")
        expect(picker.get_by_role("status")).to_contain_text("Fast " + UNSET)

    def test_step_editor_and_agent_profile_share_the_picker(self):
        wf = {"id": "wf1", "name": "Ship it", "revision": 1, "description": "", "definition": {"steps": [
            {"key": "a", "kind": "mission", "agent": "coder", "title": "T", "brief": "B", "done_when": "D",
             "model": "tier:turbo", "depends_on": []}]}}
        self.desk["workflows"] = [wf]
        self.api_get["/api/workflows/wf1"] = (200, {"workflow": wf, "runs": []})
        self.api_get["/api/agents/coder"] = (200, {"agent": self.desk["agents"][1], "preview": {}, "missions": [], "sessions": []})
        self.open("#/workflows")
        self.page.get_by_role("button", name="Edit", exact=True).click()
        picker = self.page.locator("#workflow-editor .model-picker")
        expect(picker.locator("select")).to_have_value("tier:turbo")
        expect(picker.get_by_role("status")).to_contain_text('Unknown model tier "turbo"')
        self.page.locator("#workflow-editor").get_by_role("button", name="Save workflow").click()
        self.assertEqual(self.bodies["/api/workflows/wf1"]["definition"]["steps"][0]["model"], "tier:turbo")
        self.page.keyboard.press("Escape")
        self.open("#/agents/coder")
        profile = self.page.locator("#ae-form .model-picker")
        expect(profile.locator("select")).to_have_value("tier:fast")
        expect(profile.get_by_role("status")).to_contain_text("Fast " + UNSET)
        profile.locator("select").select_option("tier:workhorse")
        self.page.locator("#ae-form").get_by_role("button", name="Save", exact=True).click()
        self.assertEqual(self.bodies["/api/agents/coder"], {"model": "tier:workhorse"})

    def test_empty_specific_model_blocks_agent_save_and_both_new_mission_paths(self):
        self.api_get["/api/agents/coder"] = (200, {"agent": self.desk["agents"][1], "preview": {}, "missions": [], "sessions": []})
        self.open("#/agents/coder")
        profile = self.page.locator("#ae-form .model-picker")
        profile.locator("select").select_option(label="A specific model ID…")
        self.page.locator("#ae-form").get_by_role("button", name="Save", exact=True).click()
        expect(self.page.locator("#toasts")).to_contain_text("Enter a model ID")
        self.assertNotIn("/api/agents/coder", self.bodies)
        expect(profile.get_by_role("status")).to_contain_text("Enter a model ID")
        profile.locator("select").select_option("")
        self.page.locator("#ae-form").get_by_role("button", name="Save", exact=True).click()
        self.assertEqual(self.bodies["/api/agents/coder"], {"model": None})
        picker = self.new_mission()
        self.page.locator("#nw-more summary").click()
        picker.locator("select").select_option(label="A specific model ID…")
        self.page.locator("#nw-brief").fill("Talk it over")
        self.page.locator("#nw-convo").click()
        expect(self.page.locator("#toasts")).to_contain_text("Enter a model ID")
        self.assertNotIn("/api/sessions", self.bodies)
        expect(self.page.locator("#toasts")).not_to_contain_text("Enter a model ID", timeout=10000)
        self.page.locator("#nw-board").click()
        expect(self.page.locator("#toasts")).to_contain_text("Enter a model ID")
        self.assertNotIn("/api/tasks", self.bodies)


class SettingsPageTests(WorkbenchHarness):
    def setUp(self):
        super().setUp()
        self.desk["agents"].append({"id": "coder", "name": "Coder", "role": "Codes"})
        self.desk["settings"].update(model_tiers={"workhorse": "mai-code-2"}, default_agent="coder", max_agents=3,
                                     default_tool="copilot", default_permissions="guarded", extra_deny=[])
        self.api_get["/api/settings"] = (200, self.desk["settings"])
        self.api_get["/api/health"] = (200, {"ok": True, "service": "krino", "version": "9.8.7"})

    def field(self, label):
        return self.page.get_by_label(label, exact=True)

    def save(self, name="Save"):
        self.page.get_by_role("button", name=name, exact=True).click()

    def test_settings_is_a_page_with_five_tabs(self):
        self.open("#/settings")
        expect(self.page.locator("#view-settings")).to_be_visible()
        self.assertEqual(self.page.locator("dialog[open]").count(), 0)
        tabs = self.page.locator("#view-settings [role=tab]")
        expect(tabs).to_have_text(TABS)
        expect(tabs.nth(0)).to_have_attribute("aria-selected", "true")
        tabs.nth(1).click()
        expect(self.page).to_have_url(re.compile(r"#/settings/models$"))
        expect(tabs.nth(1)).to_have_attribute("aria-selected", "true")
        expect(self.page.get_by_role("tabpanel")).to_contain_text("Workhorse")
        self.open("#/settings/advanced")
        expect(self.page.locator("#view-settings [role=tab]").nth(4)).to_have_attribute("aria-selected", "true")
        expect(self.page.locator("#rail a.rail-link[aria-current=page]")).to_contain_text("Settings")
        self.page.locator("#btn-settings").click()
        expect(self.page).to_have_url(re.compile(r"#/settings"))
        self.assertEqual(self.page.locator("dialog[open]").count(), 0)

    def test_settings_tabs_fit_both_sizes(self):
        for size in ({"width": 1440, "height": 900}, {"width": 390, "height": 844}):
            self.page.set_viewport_size(size)
            for tab in ("", "/models", "/clis", "/defaults", "/advanced"):
                with self.subTest(size=size["width"], tab=tab):
                    self.open("#/settings" + tab)
                    self.assertLessEqual(self.overflow(), 0)

    def test_personalization_saves_names_and_accent(self):
        self.open("#/settings")
        self.field("Product name").fill("Atlas Desk")
        self.field("Home name").fill("Bridge")
        self.field("Assistant name").fill('The "Chief"')
        self.field("Your name").fill("Sam")
        self.page.get_by_role("radio", name="#2563eb").check()
        self.save()
        expect(self.page.locator("#toasts")).to_contain_text("Settings saved")
        self.assertEqual(self.bodies["/api/settings"], {
            "product_name": "Atlas Desk", "home_name": "Bridge", "assistant_name": 'The "Chief"',
            "operator": "Sam", "accent": "#2563eb"})

    def test_accent_only_save_posts_only_the_accent_and_skips_old_names(self):
        self.desk["settings"].update(operator="x" * 60, home_name="")
        self.open("#/settings")
        expect(self.field("Your name")).to_have_value("x" * 60)
        self.page.get_by_role("radio", name="#7c3aed").check()
        self.save()
        self.assertEqual(self.bodies["/api/settings"], {"accent": "#7c3aed"})

    def test_names_count_unicode_scalars_not_utf16_units(self):
        self.open("#/settings")
        name = self.field("Home name")
        for value in ("𐐷", "𐐷" * 37 + "a\u200db"):
            name.fill("  " + value + " ")
            self.save()
            self.assertEqual(self.bodies.pop("/api/settings"), {"home_name": value})
        name.fill("𐐷" * 41)
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text("Names must be 1–40 characters on one line")
        self.assertNotIn("/api/settings", self.bodies)
        self.page.evaluate("() => { const i = document.querySelector('#view-settings input[name=home_name]');"
                           " i.value = 'a' + String.fromCharCode(0xd800); i.dispatchEvent(new Event('input', {bubbles: true})); }")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text("Names must be 1–40 characters on one line")
        self.assertNotIn("/api/settings", self.bodies)
        for bad in ("bell\u0007", "   "):
            name.fill(bad)
            self.save()
            expect(self.page.locator("#view-settings [role=alert]")).to_contain_text("Names must be 1–40 characters")
        self.assertNotIn("/api/settings", self.bodies)
        self.assertEqual(self.page.locator("#view-settings input[name=home_name]").get_attribute("maxlength"), None)

    def test_control_characters_get_a_hint_naming_the_field_while_other_limits_stay(self):
        self.open("#/settings")
        alert = self.page.locator("#view-settings [role=alert]")
        for label, bad in (("Home name", "bell\u0007"), ("Your name", "tab\there"), ("Assistant name", "a\u2028b")):
            with self.subTest(label=label):
                self.field(label).fill(bad)
                self.save()
                expect(alert).to_contain_text(f"{label} can't contain control characters or line breaks")
                self.page.reload()
                expect(self.page.locator("#conn")).to_contain_text("Live")
        self.assertNotIn("/api/settings", self.bodies)
        self.field("Home name").fill("x" * 41)
        self.save()
        expect(alert).to_have_text("Names must be 1–40 characters on one line")
        self.desk["settings"]["operator"] = "Legacy\u0007"
        self.page.reload()
        expect(self.page.locator("#conn")).to_contain_text("Live")
        self.page.get_by_role("radio", name="#16a34a").check()
        self.save()
        self.assertEqual(self.bodies["/api/settings"], {"accent": "#16a34a"})
        self.field("Your name").fill("")
        self.save()
        self.assertEqual(self.bodies["/api/settings"], {"operator": ""})

    def test_assistant_name_cannot_match_an_agent_but_a_legacy_match_is_kept(self):
        self.open("#/settings")
        self.field("Assistant name").fill("  cODER ")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text("The assistant can't share a name with agent Coder")
        self.assertNotIn("/api/settings", self.bodies)
        self.desk["settings"]["assistant_name"] = "Coder"
        self.page.reload()
        expect(self.page.locator("#conn")).to_contain_text("Live")
        self.page.get_by_role("radio", name="#16a34a").check()
        self.save()
        self.assertEqual(self.bodies["/api/settings"], {"accent": "#16a34a"})

    def test_assistant_name_unicode_caseless_collision_is_rejected(self):
        self.desk["agents"].append({
            "id": "unicode-agent", "name": "Straße", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.desk["agents"].append({
            "id": "ligature-agent", "name": "ﬀ", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.open("#/settings")
        self.field("Assistant name").fill("STRASSE")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent Straße")
        self.assertNotIn("/api/settings", self.bodies)
        self.page.reload()
        self.field("Assistant name").fill("FF")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent ﬀ")
        self.desk["agents"].append({
            "id": "angstrom-agent", "name": "Å", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("å")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent Å")
        self.desk["agents"].append({
            "id": "y-dotted-agent", "name": "Ÿ", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("ÿ")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent Ÿ")
        self.desk["agents"].append({
            "id": "dot-agent", "name": "İ", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("i\u0307")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent İ")
        self.desk["agents"].append({
            "id": "beta-agent", "name": "Β", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("ϐ")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent Β")
        self.page.reload()
        self.field("Assistant name").fill("B")
        self.save()
        self.assertEqual(
            self.page.locator("#view-settings [role=alert]").text_content() or "",
            "")
        self.assertEqual(self.bodies["/api/settings"]["assistant_name"], "B")
        self.desk["agents"].append({
            "id": "theta-agent", "name": "Θ", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("ϑ")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent Θ")
        self.page.reload()
        self.field("Assistant name").fill("T")
        self.save()
        self.assertEqual(
            self.page.locator("#view-settings [role=alert]").text_content() or "",
            "")
        self.assertEqual(self.bodies["/api/settings"]["assistant_name"], "T")
        self.desk["agents"].append({
            "id": "sigma-agent", "name": "Σ", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("ς")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent Σ")
        self.page.reload()
        self.field("Assistant name").fill("Ϲ")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent Σ")
        self.page.reload()
        self.field("Assistant name").fill("S")
        self.save()
        self.assertEqual(
            self.page.locator("#view-settings [role=alert]").text_content() or "",
            "")
        self.assertEqual(self.bodies["/api/settings"]["assistant_name"], "S")
        self.desk["agents"].append({
            "id": "phi-agent", "name": "Φ", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("ϕ")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent Φ")
        self.page.reload()
        self.field("Assistant name").fill("F")
        self.save()
        self.assertEqual(
            self.page.locator("#view-settings [role=alert]").text_content() or "",
            "")
        self.assertEqual(self.bodies["/api/settings"]["assistant_name"], "F")
        self.desk["agents"].append({
            "id": "devanagari-agent", "name": "क", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("का")
        self.save()
        self.assertEqual(
            self.page.locator("#view-settings [role=alert]").text_content() or "",
            "")
        self.assertEqual(self.bodies["/api/settings"]["assistant_name"], "का")
        self.desk["agents"].append({
            "id": "cyrillic-agent", "name": "В", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("ᲀ")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent В")
        self.page.reload()
        self.field("Assistant name").fill("B")
        self.save()
        self.assertEqual(
            self.page.locator("#view-settings [role=alert]").text_content() or "",
            "")
        self.assertEqual(self.bodies["/api/settings"]["assistant_name"], "B")
        self.desk["agents"].append({
            "id": "spacing-agent", "name": "Ada", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("¨Ada")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent Ada")
        self.page.reload()
        self.field("Assistant name").fill("\ufeffAda")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent Ada")
        self.page.reload()
        self.field("Assistant name").fill("A\ufeffda")
        self.save()
        self.assertEqual(
            self.page.locator("#view-settings [role=alert]").text_content() or "",
            "")
        self.desk["agents"].append({
            "id": "tall-hard-sign-agent", "name": "ᲆ", "builtin": None,
            "tool": "copilot", "permissions": "guarded", "mode": "ordinary",
        })
        self.page.reload()
        self.field("Assistant name").fill("ъ")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "The assistant can't share a name with agent ᲆ")
        self.page.reload()
        self.field("Assistant name").fill("\ufeff")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "Names must be 1–40 characters on one line")
        self.page.reload()
        forty = "A" * 40
        self.field("Assistant name").fill(forty + "\ufeff")
        self.save()
        self.assertEqual(self.bodies["/api/settings"]["assistant_name"], forty)
        self.page.reload()
        self.field("Assistant name").fill(("A" * 39) + "\ufeffA")
        self.save()
        expect(self.page.locator("#view-settings [role=alert]")).to_contain_text(
            "Names must be 1–40 characters on one line")

    def test_assistant_rename_that_only_changes_case_or_spaces_is_not_a_new_clash(self):
        self.desk["settings"]["assistant_name"] = "Coder"
        self.open("#/settings")
        self.field("Assistant name").fill(" coder ")
        self.save()
        self.assertEqual(self.bodies["/api/settings"], {"assistant_name": "coder"})
        del self.bodies["/api/settings"]
        self.field("Assistant name").fill("Coder2")
        self.save()
        expect(self.page.locator("#personalization-error")).to_have_text("")
        self.assertEqual(self.bodies["/api/settings"], {"assistant_name": "Coder2"})

    def test_blank_operator_clears_the_name(self):
        self.open("#/settings")
        self.field("Your name").fill("")
        self.save()
        self.assertEqual(self.bodies["/api/settings"], {"operator": ""})

    def test_what_agents_are_told_uses_the_operator_or_the_operator_word(self):
        self.open("#/settings")
        told = self.page.locator("[data-agents-told]")
        expect(told).to_contain_text('You are an agent working for "Pat".')
        self.field("Your name").fill('Sam "S"')
        expect(told).to_contain_text('working for "Sam \\"S\\"".')
        self.field("Your name").fill("   ")
        expect(told).to_contain_text('working for "the operator".')
        self.field("Assistant name").fill("Jun")
        expect(told).to_contain_text('Their assistant is called "Jun".')

    def test_settings_shows_powered_by_krino(self):
        self.desk["settings"]["product_name"] = "Atlas Desk"
        self.open("#/settings")
        expect(self.page.locator("[data-powered-by]")).to_have_text("Powered by Krino 9.8.7")
        stays = self.page.locator("[data-stays-krino]")
        expect(stays).to_contain_text("krino")
        expect(stays).to_contain_text("KRINO_")
        expect(stays).to_contain_text("krino-state")

    def test_models_tab_saves_tiers_only(self):
        self.open("#/settings/models")
        expect(self.field("Workhorse")).to_have_value("mai-code-2")
        self.field("Fast").fill("tiny")
        self.save()
        self.assertEqual(self.bodies["/api/settings"], {"model_tiers": {"fast": "tiny", "workhorse": "mai-code-2", "frontier": None}})

    def test_held_schedule_links_to_mapping_then_requires_explicit_enable(self):
        reason = "Fast isn't set up. Set it in Settings → Models, or pick another model."
        schedule = {"id": "held", "name": "Nightly", "enabled": False, "blocked_reason": reason, "every_minutes": 5}
        self.desk["schedules"] = [schedule]
        self.open("#/settings/advanced")
        self.page.get_by_label("Show legacy schedules").check()
        row = self.page.locator("#schedule-list article")
        expect(row).to_contain_text(reason)
        row.get_by_role("link", name="Open model settings").click()
        self.field("Fast").fill("fixture-model")
        self.save()
        self.assertEqual(self.bodies["/api/settings"]["model_tiers"]["fast"], "fixture-model")
        self.page.get_by_role("tab", name="Advanced").click()
        self.page.get_by_label("Show legacy schedules").check()
        toggle = row.get_by_role("switch", name="Enabled: Nightly")
        expect(toggle).not_to_be_checked()
        expect(row).to_contain_text(reason)
        toggle.check()
        expect(self.page.locator("#toasts")).to_contain_text("Schedule enabled")
        self.assertEqual(self.posts, [("POST", "/api/settings"), ("POST", "/api/schedules/held")])
        self.assertEqual(self.bodies["/api/schedules/held"], {"enabled": True})
        # A later desk response, not the toggle itself, reports the fixture dispatch.
        schedule.update(enabled=True, blocked_reason=None, session_id="scheduled-conversation")
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        expect(row.get_by_role("link", name="Last conversation")).to_have_attribute("href", "#/session/scheduled-conversation")
        expect(toggle).to_be_checked()
        expect(toggle).to_be_focused()
        expect(row).not_to_contain_text(reason)

    def test_schedule_switch_keeps_focus_when_its_unchanged_row_moves(self):
        schedules = [{"id": name, "name": name, "enabled": True, "every_minutes": 5} for name in ("A", "B")]
        self.desk["schedules"] = schedules
        self.open("#/settings/advanced")
        self.page.get_by_label("Show legacy schedules").check()
        names = self.page.locator("#schedule-list .sched-name")
        expect(names).to_have_text(["A", "B"])
        toggle = self.page.get_by_role("switch", name="Enabled: B", exact=True)
        toggle.focus()
        expect(toggle).to_be_focused()
        original = toggle.element_handle()
        schedules[0]["enabled"] = False
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        expect(names).to_have_text(["B", "A"])
        self.assertTrue(toggle.evaluate("(el, original) => el === original", original))
        expect(toggle).to_be_focused()
        self.assertEqual(self.posts, [])

    def test_clis_and_defaults_tabs_keep_their_controls(self):
        self.api_get["/api/settings"] = (200, {**self.desk["settings"],
            "server_harness": {"protocol": "opencode-health-v1", "url": "http://127.0.0.1:7777"}})
        self.api_post["/api/harnesses/server/test"] = {"connected": True, "ready": True, "can_execute": False}
        self.open("#/settings/clis")
        self.page.get_by_role("button", name="Test connection").click()
        expect(self.page.get_by_role("status").filter(has_text="execution unavailable")).to_be_visible()
        self.field("Claude executable").fill(r"C:\fixtures\claude.exe")
        self.field("Claude model ID").fill("fixture-model")
        self.page.get_by_label("Supply the dedicated KRINO_CLAUDE_API_KEY to Claude").check()
        self.save()
        body = self.bodies["/api/settings"]
        self.assertEqual(body["generic_harness"], {"protocol": "claude-print-v1", "executable": r"C:\fixtures\claude.exe",
                                                   "model": "fixture-model", "secret_env": "KRINO_CLAUDE_API_KEY"})
        self.assertEqual(body["server_harness"]["url"], "http://127.0.0.1:7777")
        self.open("#/settings/defaults")
        self.field("Max agents at once").fill("5")
        self.page.get_by_label("Default permissions").select_option("read-only")
        self.save()
        body = self.bodies["/api/settings"]
        self.assertEqual((body["max_agents"], body["default_permissions"], body["default_agent"]), (5, "read-only", "coder"))
        self.assertNotIn("model_tiers", body)

    def test_advanced_tab_holds_plumbing(self):
        self.desk["watches"] = [{"id": "w1", "task_id": 7, "status": "active", "triggers": ["done"], "created_at": STAMP}]
        self.desk["schedules"] = [{"id": "s1", "name": "Nightly audit", "every_minutes": 60, "enabled": True, "workspace": "C:\\w",
                                   "prompt": "Audit", "fresh_conversation": True}]
        self.desk["settings"]["extra_deny"] = ["shell(rm -rf)"]
        self.open("#/settings/advanced")
        toggle = self.page.get_by_label("Show technical details by default")
        toggle.check()
        self.assertEqual(self.page.evaluate("localStorage.getItem('krino.technicalOpen')"), "1")
        toggle.uncheck()
        self.assertIsNone(self.page.evaluate("localStorage.getItem('krino.technicalOpen')"))
        checkins = self.page.locator("#watches-list")
        expect(checkins).to_contain_text("T-7")
        expect(self.page.get_by_role("heading", name="Assistant watches")).to_be_visible()
        deny = self.field("Extra deny rules")
        expect(deny).to_have_value("shell(rm -rf)")
        deny.fill("shell(rm -rf)\nshell(curl)")
        self.save("Save advanced settings")
        self.assertEqual(self.bodies["/api/settings"], {"extra_deny": ["shell(rm -rf)", "shell(curl)"]})
        expect(self.page.locator("#schedule-list")).not_to_be_visible()
        legacy = self.page.get_by_label("Show legacy schedules")
        legacy.check()
        expect(self.page.locator("#schedule-list")).to_contain_text("Nightly audit")
        self.page.locator("#schedule-add summary").click()
        form = self.page.locator("#schedule-form")
        form.get_by_label("Name", exact=True).fill("Weekly")
        form.get_by_label("Prompt", exact=True).fill("Do it")
        form.get_by_label("Project folder", exact=True).fill("C:\\w")
        form.get_by_role("button", name="Add schedule").click()
        self.assertEqual(self.bodies["/api/schedules"]["name"], "Weekly")
        checkins.get_by_role("button", name="Delete watch").click()
        self.page.wait_for_timeout(100)
        self.assertIn(("DELETE", "/api/watches/w1"), self.posts)

    def test_advanced_explains_the_fixed_hourly_check_in_cap_before_enabling(self):
        self.open("#/settings/advanced")
        form = self.page.locator("#form-advanced")
        expect(form).to_contain_text("10 automatic check-ins per rolling hour")
        text = form.inner_text()
        self.assertNotRegex(text, r"(?i)reached|budget")
        self.assertEqual(form.locator("input[type=number], input[name*=limit], input[name*=budget]").count(), 0)
        described = form.get_by_label("Allow automatic check-ins").get_attribute("aria-describedby")
        self.assertTrue(described)
        expect(self.page.locator(f"#{described}")).to_contain_text("rolling hour")

    def test_missions_page_no_longer_holds_watches_or_legacy_schedules(self):
        self.open("#/missions")
        self.assertEqual(self.page.locator("#view-missions #watches-list, #view-missions #schedule-list").count(), 0)
        self.assertEqual(self.page.locator("#view-missions #legacy-schedules").count(), 0)

    def test_leaving_settings_keeps_a_pending_send_and_its_conversation(self):
        self.open("#/session/asst")
        self.page.locator("#sv-msg").fill("hold on")
        self.page.locator("#sv-send").click()
        self.page.locator("#rail a.rail-link", has_text="Settings").click()
        expect(self.page.locator("#view-settings")).to_be_visible()
        expect(self.page.locator("#pending-sends")).to_contain_text("Undo")
        self.page.locator("#pending-sends").get_by_role("button", name="Undo").click()
        expect(self.page.locator("#pending-sends .toast")).to_have_count(0)
        request = self.bodies["/api/assistant/message"]
        self.assertEqual(request["session_id"], "asst")
        self.assertEqual(self.pending_sends[request["request_id"]]["status"], "cancelled")

    def test_a_late_settings_answer_cannot_overwrite_an_edit(self):
        self.open("#/settings")
        self.field("Home name").fill("Typed")
        self.page.evaluate("import('/ui/modules/core.js').then((m) => m.poll())")
        self.page.wait_for_timeout(200)
        expect(self.field("Home name")).to_have_value("Typed")

    def test_glossary_page_renders_served_entries(self):
        hostile = "<img src=x onerror=alert(1)>"
        self.api_get["/api/glossary"] = (200, [
            {"term": "Mission", "meaning": "An outcome with \"Done when\", owned by one agent", "avoid": "task"},
            {"term": hostile, "meaning": hostile}])
        self.open("#/glossary")
        page = self.page.locator("#view-glossary")
        expect(page.get_by_role("heading", name="Mission", exact=True)).to_be_visible()
        expect(page).to_contain_text('An outcome with "Done when", owned by one agent')
        expect(page).to_contain_text("Avoid: task")
        expect(page).to_contain_text(hostile)
        self.assertEqual(self.page.locator("img").count(), 0)
        self.assertEqual(self.overflow(), 0)


class WorkflowRunTests(WorkbenchHarness):
    def setUp(self):
        super().setUp()
        self.definition = {"steps": [
            {"key": "build", "kind": "script", "command": "cargo", "args": ["test"], "timeout_seconds": 30,
             "depends_on": [], "routes": {"__proto__": ["spec"], "ok": ["ghost"]}, "default_route": []},
            {"key": "spec", "kind": "mission", "agent": "assistant", "title": "Write", "brief": "b",
             "done_when": "d", "depends_on": ["build", "gone"]},
            {"key": "review", "kind": "gate", "prompt": "Ship?", "depends_on": ["spec"], "send_back_targets": ["spec"]}]}
        self.wf = {"id": "wf1", "name": "Ship it", "revision": 3, "description": "", "definition": self.definition}
        self.run = {"id": "r1", "workflow_id": "wf1", "status": "running", "workspace": "C:\\w", "definition_revision": 2,
                    "created_at": STAMP, "run_number": 2, "definition": self.definition, "steps": [
                        {"id": 1, "step_key": "build", "kind": "script", "attempt": 1, "status": "done"},
                        {"id": 2, "step_key": "spec", "kind": "mission", "attempt": 2, "status": "running", "task_id": 7,
                         "mission_code": "T-7"},
                        {"id": 4, "step_key": "review", "kind": "gate", "attempt": 1, "status": "gate"}]}
        self.desk["workflows"] = [self.wf]
        self.desk["workflow_runs"] = [{"id": "r1", "workflow_id": "wf1", "status": "gate", "created_at": STAMP, "run_number": 2,
                                       "definition_revision": 2},
                                      {"id": "r0", "workflow_id": "wf1", "status": "done", "created_at": "2026-12-04T10:00:00Z",
                                       "run_number": 1, "definition_revision": 1},
                                      {"id": "x9", "workflow_id": "other", "status": "done", "created_at": STAMP, "run_number": 9}]
        self.desk["needs_you"] = [{"kind": "workflow_gate", "run_id": "r1", "workflow_id": "wf1", "step_key": "review",
                                   "attempt": 1, "decision_id": "d1", "prompt": "Ship?", "send_back_targets": ["spec"],
                                   "upstream": [], "routes": {"small": ["a"]}}]
        self.api_get["/api/workflow-runs/r1"] = (200, {"run": self.run})
        self.api_get["/api/workflows/wf1"] = (200, {"workflow": self.wf, "runs": []})

    def real_posts(self):
        return [p for p in self.posts if not p[1].endswith("/preview-step")]

    def edit(self):
        self.open("#/workflows")
        self.page.get_by_role("button", name="Edit", exact=True).click()
        return self.page.locator("#workflow-editor")

    def test_run_nodes_never_repeat_kind_as_status(self):
        self.open("#/workflow-run/r1")
        node = self.page.locator("g.dag-node[data-step-key='review']")
        expect(node).to_contain_text("Gate · Pat")
        expect(node).to_contain_text("waiting for you")
        for el in self.page.locator("g.dag-node").all():
            shown = el.evaluate("(g) => [...g.querySelectorAll('text')].map((t) => t.textContent).join(' ')")
            self.assertEqual(shown.lower().count("gate"), 1 if "review" in shown else 0)
            self.assertLessEqual(el.get_attribute("aria-label").lower().count("gate"), 1)
        expect(self.page.locator("g.dag-node[data-step-key='spec']")).to_contain_text("Mission · Assistant")

    def test_attempt_history_uses_ordinals_and_hides_raw_ids(self):
        self.open("#/workflow-run/r1")
        inspector = self.page.locator("#workflow-run-detail")
        expect(inspector).to_contain_text("Attempt 2")
        expect(inspector).not_to_contain_text("Step run")
        self.page.locator("g.dag-node[data-step-key='spec']").click()
        technical = inspector.locator(".workflow-attempt details[data-technical]")
        expect(technical.first).to_contain_text("Attempt ID:")

    def test_telemetry_internals_are_folded_on_the_run_page(self):
        self.run["telemetry"] = {"attempts": 2, "reworks": 1, "tool_calls_recorded": 3}
        self.run["steps"][1]["telemetry"] = {"attempt": 2, "reworks": 1, "tool_calls_recorded": 3, "tool_calls_unidentified": 1,
                                             "agent_runs": 2, "models": ["m"],
                                             "native_launches": [{"run_id": "run-77", "activation_recorded": True,
                                                                  "resolved_model": "mai-code-2", "reported_models": ["m"]}]}
        self.open("#/workflow-run/r1")
        self.page.locator("g.dag-node[data-step-key='spec']").click()
        inspector = self.page.locator(".step-inspector")
        header = self.page.locator("#workflow-run-detail > article").first
        self.assertNotIn("Recorded telemetry", header.inner_text())
        self.assertNotIn("revision 2", header.inner_text())
        self.assertNotIn("Telemetry", inspector.inner_text())
        self.assertNotIn("Run r1", inspector.inner_text())
        expect(inspector).to_contain_text("Run 2")
        header.locator("[data-technical] > summary").click()
        self.assertIn("3 tool calls recorded", header.inner_text())
        inspector.locator("[data-technical] > summary").last.click()
        folded = inspector.inner_text()
        for jargon in ("Of which without a tool ID", "each counted once, not merged", "Activated native runs", "Native run run-77",
                       "launch model: mai-code-2"):
            self.assertIn(jargon, folded)

    def test_run_heading_names_workflow_number_project_and_revisions(self):
        self.open("#/workflow-run/r1")
        detail = self.page.locator("#workflow-run-detail")
        expect(detail.locator("h1")).to_have_text("Ship it · Run 2 running")
        expect(detail).to_contain_text("in W")
        expect(detail.locator("details[data-technical]").first).to_contain_text("Executed revision 2 (the latest is 3)")
        expect(detail.locator("details[data-technical]").first).to_contain_text("r1")

    def test_old_run_outside_the_desk_list_keeps_its_server_number(self):
        old = dict(self.run, id="r-old", run_number=7)
        self.api_get["/api/workflow-runs/r-old"] = (200, {"run": old})
        self.desk["workflow_runs"] = [{"id": f"n{i}", "workflow_id": "wf1", "status": "done", "created_at": STAMP} for i in range(100)]
        self.open("#/workflow-run/r-old")
        expect(self.page.locator("#workflow-run-detail h1")).to_have_text("Ship it · Run 7 running")
        self.desk["workflow_runs"].append({"id": "n100", "workflow_id": "wf1", "status": "done", "created_at": STAMP})
        self.open("#/workflow-run/r-old")
        expect(self.page.locator("#workflow-run-detail h1")).to_have_text("Ship it · Run 7 running")
        expect(self.page.locator("#workflow-run-detail details[data-technical]").first).to_contain_text("r-old")

    def test_workflow_outside_the_recent_window_explains_the_window_not_an_empty_history(self):
        self.desk["workflow_runs"] = [{"id": "x9", "workflow_id": "other", "status": "done", "created_at": STAMP, "run_number": 9}]
        self.open("#/workflows")
        recent = self.page.locator("[data-workflow-id='wf1'] section.recent-runs")
        expect(recent).to_contain_text("latest runs")
        expect(recent).to_contain_text("Older runs may exist")
        self.assertNotRegex(recent.inner_text(), r"(?i)no recent runs|no runs yet|never run")

    def test_older_run_uses_its_real_number_in_the_browser_title(self):
        old = dict(self.run, id="r-old", run_number=7)
        self.api_get["/api/workflow-runs/r-old"] = (200, {"run": old})
        self.desk["workflow_runs"] = [{"id": f"n{i}", "workflow_id": "wf1", "status": "done", "created_at": STAMP} for i in range(100)]
        self.open("#/workflow-run/r-old")
        expect(self.page.locator("#workflow-run-detail h1")).to_have_text("Ship it · Run 7 running")
        expect(self.page).to_have_title(re.compile(r"Run 7 · "))

    def test_run_title_without_a_server_number_invents_none(self):
        old = {k: v for k, v in self.run.items() if k != "run_number"} | {"id": "r-legacy"}
        self.api_get["/api/workflow-runs/r-legacy"] = (200, {"run": old})
        self.desk["workflow_runs"] = []
        self.open("#/workflow-run/r-legacy")
        expect(self.page.locator("#workflow-run-detail h1")).to_contain_text("Workflow run")
        expect(self.page).to_have_title(re.compile(r"^(\(\d+\) )?Workflow run · "))

    def test_steps_table_columns(self):
        self.open("#/workflow-run/r1")
        table = self.page.locator("#workflow-run-detail table.steps-table")
        self.assertEqual(table.locator("thead th").all_inner_texts(), ["Step", "Kind", "Status", "Attempt", "Mission"])
        rows = [[c.strip() for c in row.locator("th, td").all_inner_texts()] for row in table.locator("tbody tr").all()]
        self.assertEqual(rows, [["build", "Script", "done", "1", "—"], ["spec", "Mission", "running", "2", "T-7"],
                                ["review", "Gate", "waiting for you", "1", "—"]])

    def test_selecting_a_node_never_posts(self):
        self.open("#/workflow-run/r1")
        for key in ("review", "spec", "build"):
            self.page.locator(f"g.dag-node[data-step-key='{key}']").click()
            expect(self.page.locator(".step-inspector")).to_contain_text(key)
        self.page.locator("g.dag-node[data-step-key='review']").focus()
        self.page.keyboard.press("Enter")
        self.assertEqual(self.real_posts(), [])

    def test_run_page_gate_card_posts_the_chosen_route_and_decision(self):
        self.open("#/workflow-run/r1")
        gate = self.page.locator("#workflow-run-detail .need-workflow-gate")
        gate.get_by_label("small").check()
        gate.get_by_role("button", name="Accept", exact=True).click()
        expect(gate).to_contain_text("Decision recorded")
        self.assertEqual(self.bodies["/api/workflow-runs/r1/gates/review"], {"action": "approve", "route": "small", "decision_id": "d1"})

    def test_editor_uses_pick_lists_not_comma_text(self):
        dialog = self.edit()
        spec = dialog.locator("fieldset[data-step-kind='mission']")
        deps = spec.get_by_role("group", name="Depends on")
        expect(deps.get_by_role("checkbox")).to_have_count(3)
        expect(deps.get_by_label("build")).to_be_checked()
        expect(deps.get_by_label("gone")).to_be_checked()
        expect(deps.get_by_label("gone")).to_have_accessible_name("gone (no step has this key)")
        expect(deps.get_by_label("review")).not_to_be_checked()
        expect(deps.get_by_label("spec")).to_have_count(0)
        expect(spec.get_by_role("textbox", name="Depends on")).to_have_count(0)
        gate = dialog.locator("fieldset[data-step-kind='gate']")
        expect(gate.get_by_role("group", name="Send back to").get_by_label("spec")).to_be_checked()
        expect(gate.get_by_role("textbox", name="Send back targets")).to_have_count(0)
        deps.get_by_label("review").check()
        dialog.get_by_label("Key", exact=True).nth(2).fill("renamed")
        dialog.get_by_label("Key", exact=True).nth(2).press("Tab")
        expect(deps.get_by_label("review")).to_have_count(0)
        expect(deps.get_by_label("renamed")).to_be_checked()
        dialog.get_by_role("button", name="Save workflow").click()
        saved = self.bodies["/api/workflows/wf1"]["definition"]["steps"]
        self.assertEqual(saved[1]["depends_on"], ["build", "gone", "renamed"])
        self.assertEqual(saved[0]["routes"]["ok"], ["ghost"])

    def test_each_workflow_lists_its_recent_runs_with_numbers_and_plain_status(self):
        self.open("#/workflows")
        card = self.page.locator("[data-workflow-id='wf1']")
        runs = card.locator("section.recent-runs li")
        self.assertEqual(runs.count(), 2)
        expect(runs.nth(0).locator("a")).to_have_text("Run 2")
        expect(runs.nth(0)).to_contain_text("waiting for you")
        expect(runs.nth(1).locator("a")).to_have_text("Run 1")
        expect(runs.nth(1)).to_contain_text("done")
        shown = card.evaluate("(c) => c.innerText")
        for raw in ("wf1", "r1", "r0", "x9"):
            self.assertNotIn(raw, shown.replace("Ship it", ""))
        card.locator("section.recent-runs details[data-technical]").first.locator("summary").click()
        expect(runs.nth(0)).to_contain_text("r1")
        expect(self.page.locator("[data-workflow-id='wf1'] > details[data-technical]")).to_have_count(1)

    def test_renaming_a_key_never_rewrites_an_already_missing_reference(self):
        dialog = self.edit()
        deps = dialog.locator("fieldset[data-step-kind='mission']").get_by_role("group", name="Depends on")
        deps.get_by_label("review").check()
        key = dialog.get_by_label("Key", exact=True).nth(2)
        key.fill("g")
        key.press_sequentially("one2")
        key.press("Tab")
        expect(deps.get_by_label("gone2")).to_be_checked()
        expect(deps.get_by_label("gone (no step has this key)")).to_be_checked()
        dialog.get_by_role("button", name="Save workflow").click()
        saved = self.bodies["/api/workflows/wf1"]["definition"]["steps"]
        self.assertEqual(saved[1]["depends_on"], ["build", "gone", "gone2"])
        self.assertEqual(saved[2]["key"], "gone2")

    def test_key_collision_keeps_references_visible_until_the_key_is_repaired(self):
        dialog = self.edit()
        deps = dialog.locator("fieldset[data-step-kind='mission']").get_by_role("group", name="Depends on")
        deps.get_by_label("review").check()
        key = dialog.get_by_label("Key", exact=True).nth(2)
        key.fill("spec")
        key.press("Tab")
        expect(deps.get_by_label("review (no step has this key)")).to_be_checked()
        key.fill("")
        key.press_sequentially("review2")
        key.press("Tab")
        expect(deps.get_by_label("review2")).to_be_checked()
        expect(deps.get_by_label("gone (no step has this key)")).to_be_checked()
        dialog.get_by_role("button", name="Save workflow").click()
        saved = self.bodies["/api/workflows/wf1"]["definition"]["steps"]
        self.assertEqual(saved[1]["depends_on"], ["build", "gone", "review2"])

    def test_editor_saves_gate_routes(self):
        dialog = self.edit()
        build = dialog.locator("fieldset[data-step-kind='script']")
        targets = build.get_by_role("group", name="Steps to run")
        expect(targets).to_have_count(2)
        targets.nth(0).get_by_label("review").check()
        targets.nth(1).get_by_label("spec").check()
        build.get_by_role("group", name="Default route").get_by_label("review").check()
        build.get_by_role("button", name="Add route").click()
        build.get_by_label("Route label").nth(2).fill("constructor")
        build.get_by_role("group", name="Steps to run").nth(2).get_by_label("spec").check()
        dialog.locator("fieldset[data-step-kind='gate']").get_by_role("group", name="Send back to").get_by_label("build").check()
        dialog.get_by_role("button", name="Save workflow").click()
        expect(self.page.locator("#toasts")).to_contain_text("Workflow saved")
        saved = self.bodies["/api/workflows/wf1"]["definition"]["steps"]
        self.assertEqual(list(saved[0]["routes"].keys()), ["__proto__", "ok", "constructor"])
        self.assertEqual(saved[0]["routes"], {"__proto__": ["spec", "review"], "ok": ["ghost", "spec"], "constructor": ["spec"]})
        self.assertEqual(saved[0]["default_route"], ["review"])
        self.assertEqual(saved[2]["send_back_targets"], ["spec", "build"])

    def test_mobile_long_ambiguous_key_can_be_corrected_in_place(self):
        long_key = "build_" + "abcdefgh" * 24
        self.definition["steps"][0]["key"] = long_key
        self.definition["steps"][2]["key"] = long_key
        self.definition["steps"][1]["depends_on"] = [long_key]
        self.page.set_viewport_size({"width": 390, "height": 844})
        dialog = self.edit()
        deps = dialog.get_by_role("group", name="Depends on").nth(1)
        bad = deps.locator("label.invalid").filter(has_text="more than one step")
        expect(bad.get_by_role("checkbox")).to_be_checked()
        self.assertGreaterEqual(contrast(channels(bad.evaluate("el => getComputedStyle(el).color")), WHITE), 4.5)
        self.assertLessEqual(bad.bounding_box()["width"], 390)
        dialog.get_by_label("Key", exact=True).nth(2).fill("review")
        dialog.get_by_label("Key", exact=True).nth(2).press("Tab")
        expect(deps.locator("label.invalid")).to_have_count(0)
        expect(deps.get_by_label(long_key, exact=True)).to_be_checked()

    def test_empty_specific_model_stays_visibly_invalid_and_blocks_the_save(self):
        dialog = self.edit()
        picker = dialog.locator(".model-picker")
        picker.locator("select").select_option(label="A specific model ID…")
        expect(picker.get_by_role("status")).to_contain_text("Enter a model ID")
        expect(picker.locator("select")).to_have_value("__custom")
        dialog.get_by_role("button", name="Save workflow").click()
        expect(dialog.get_by_role("alert")).to_contain_text("Enter a model ID")
        self.assertNotIn("/api/workflows/wf1", self.bodies)
        picker.locator("select").select_option("")
        expect(picker.get_by_role("status")).to_contain_text("Uses")
        picker.locator("select").select_option("tier:frontier")
        dialog.get_by_role("button", name="Save workflow").click()
        self.assertEqual(self.bodies["/api/workflows/wf1"]["definition"]["steps"][1]["model"], "tier:frontier")


class PlainCopyTests(WorkbenchHarness):
    """Task 16: plain copy on the surface, exact technical wording one click away, plumbing only when it matters."""

    def setUp(self):
        super().setUp()
        self.coder = {"id": "coder", "name": "Coder", "role": "Codes", "mode": "fresh"}
        self.desk["agents"].append(self.coder)
        self.desk["settings"].update(model_tiers={"workhorse": "mai-code-2"})
        self.api_get["/api/settings"] = (200, self.desk["settings"])
        self.api_get["/api/health"] = (200, {"ok": True, "service": "krino", "version": "9.8.7"})
        self.preview = {"allowed_dirs": ["C:\\extra"], "flags": ["--add-dir", "C:\\extra"]}
        self.api_get["/api/agents/coder"] = (200, {"agent": self.coder, "preview": self.preview, "missions": [], "sessions": []})
        self.api_get["/api/projects/1"] = (200, {"project": {**self.desk["workspaces"][0], "missions_open": 0, "working": 0},
                                                 "missions": [], "channel": [], "messages": [], "memory": []})

    def visible(self):
        return self.page.evaluate("document.body.innerText")

    def folded(self):
        return self.page.evaluate("[...document.querySelectorAll('[data-technical]')].map((d) => d.textContent).join('\\n')")

    def assert_folded(self, *phrases):
        visible, folded = self.visible(), self.folded()
        for phrase in phrases:
            with self.subTest(phrase=phrase):
                self.assertNotIn(phrase, visible)
                self.assertIn(phrase, folded)

    def test_listed_jargon_appears_only_inside_technical_details(self):
        self.open("#/agents/coder")
        expect(self.page.locator("#ae-preview")).to_contain_text("What each run gets")
        self.assert_folded("--add-dir", "loads .github/skills")
        self.assertEqual(self.visible().count("trusts the skills and agents"), 1)
        field = self.page.locator("#ae-form div").filter(has=self.page.locator(":scope > label > textarea[name=allowed_dirs]"))
        fold = field.locator(":scope > details[data-technical]")
        fold.locator("summary").click()
        expect(fold.get_by_text("loads .github/skills", exact=False)).to_be_visible()
        self.page.evaluate("import('/ui/modules/core.js').then(m => m.poll())")
        expect(fold.get_by_text("loads .github/skills", exact=False)).to_be_visible()
        self.desk["needs_you"] = [card_fixtures()["approval"]]
        self.desk.pop("grouped_needs", None)
        self.open("#/inbox")
        expect(self.page.locator("#needs-list .need-approval")).to_be_visible()
        self.assert_folded("ap1 · dir_access", "--add-dir")
        self.open("#/settings/clis")
        expect(self.page.locator("#form-clis")).to_be_visible()
        self.assertNotIn("supervised exit", self.visible())
        self.assertNotIn("workspace grants", self.visible())
        self.assertIn("supervised exit", self.folded())
        self.desk["routines"] = [{"id": "r1", "name": "Weekly", "agent_id": "coder", "workspace": "C:\\w", "workspace_id": 1,
                                  "repeat": {"kind": "weekly", "weekdays": [1], "time": "09:00", "timezone": "local"},
                                  "enabled": True, "revision": 1}]
        self.desk["standing_queues"] = [{"agent_id": "coder", "project_id": 1, "revision": 2, "paused": True,
                                         "reason": "Paused by you", "entries": []}]
        self.open("#/projects/1")
        self.open_project_tab("Routines")
        expect(self.page.locator("#project-routines")).to_contain_text("Weekly")
        self.assert_folded("a DST gap skips the slot", "separate worker routes")
        self.assertNotIn("host local time", self.visible())

    def test_answers_note_names_the_wait_in_plain_words(self):
        self.page.route("**/api/sessions/asst", lambda r: r.fulfill(json={
            "session": self.desk["sessions"][0], "output": [], "runs": [], "events": [
                {"id": 1, "type": "CUSTOM", "name": "krino.answers", "at": STAMP, "value": {"round": 1, "delivery": "read_answers"}}]}))
        self.open("#/session/asst")
        expect(self.page.locator("#sv-head")).to_be_visible()
        expect(self.page.locator(".tl-note", has_text="Your answers")).to_be_visible()
        self.assertNotIn("read_answers", self.visible())

    def test_answers_note_uses_the_real_delivery_wording_and_leaves_history_alone(self):
        saved = "Sent. delivered in the run, said the old transcript."
        events = [{"id": 1, "type": "CUSTOM", "name": "krino.answers", "at": STAMP, "value": {"round": 1, "delivery": "next_tool_result"}},
                  {"id": 2, "type": "CUSTOM", "name": "krino.operator_message", "at": STAMP, "value": saved}]
        self.page.route("**/api/sessions/asst", lambda r: r.fulfill(json={
            "session": self.desk["sessions"][0], "output": [], "runs": [], "events": events}))
        self.open("#/session/asst")
        note = self.page.locator(".tl-note", has_text="Your answers")
        expect(note).to_contain_text("The agent picks it up with its next tool call")
        self.assertNotIn("delivered in the run", note.inner_text())
        expect(self.page.locator("#tl-list")).to_contain_text(saved)

    def test_approval_asks_on_home_tell_folder_access_from_an_action_without_clipping_requests(self):
        group = json.loads(Path(__file__).with_name("approval_checklist.json").read_text(encoding="utf-8"))
        cards = group["items"]
        structured = cards[1]["target"]
        self.desk["grouped_needs"] = [{"group_id": "session:asst", **group}]
        self.desk["needs_you"] = cards
        self.open_activity()
        rows = self.page.locator("#insp-needs .insp-ask")
        for i, step in enumerate(group["checklist"]):
            expect(rows.nth(i)).to_contain_text(step["label"])
        long_cards = [dict(cards[0], target="C:\\work\\" + ("very_long\\" * 40) + "last"),
                      dict(cards[1], target="POST /api/questions/q1/answers\n" + "{\"allow_publish\":true}" * 30)]
        folder_label = ("Approve or deny folder access. " + ("folder detail " * 8) +
                        "Open Inbox for the full request.")
        action_label = ("Approve or deny an action. " + ("action detail " * 9) +
                        "Open Inbox for the full request.")
        self.assertGreater(len(folder_label), 110)
        self.assertGreater(len(action_label), 110)
        long_group = {"group_id": "session:asst", "kind": "approval", "title": "Long approvals",
                      "items": long_cards,
                      "checklist": [
                          {"step": 1, "kind": "approval", "ref": "a-dir", "label": folder_label},
                          {"step": 2, "kind": "approval", "ref": "a-act", "label": action_label},
                      ]}
        self.desk["grouped_needs"] = [long_group]
        self.desk["needs_you"] = long_cards
        self.page.reload()
        expect(self.page.locator("#conn")).to_contain_text("Live")
        long_rows = self.page.locator("#insp-needs .insp-ask")
        self.assertGreaterEqual(long_rows.count(), 2)
        for i in range(long_rows.count()):
            row_text = long_rows.nth(i).inner_text()
            expect(long_rows.nth(i)).to_contain_text("Open Inbox for the full request.")
            self.assertIn("…", row_text)
            self.assertNotIn("very_long", row_text)
            self.assertNotIn("allow_publish", row_text)
        self.desk.pop("grouped_needs", None)
        self.open()
        expect(rows.nth(0)).to_contain_text("folder access")
        expect(rows.nth(1)).to_contain_text("an action")
        text = self.page.locator("#insp-needs").inner_text()
        self.assertNotIn("allow_publish", text)
        self.assertNotIn("POST /api", text)
        self.desk["needs_you"] = [cards[1]]
        self.open("#/inbox")
        card = self.page.locator("#needs-list .need-approval")
        expect(card.locator("p.pre.literal").first).to_have_text(structured)

    def test_watches_budgets_queues_and_legacy_schedules_hidden_by_default(self):
        self.desk["watches"] = [{"id": "w1", "task_id": 7, "status": "active", "triggers": ["done"], "created_at": STAMP}]
        self.desk["schedules"] = [{"id": "s1", "name": "Nightly audit", "every_minutes": 60, "enabled": True, "workspace": "C:\\w"}]
        self.desk["standing_queues"] = [{"agent_id": "coder", "project_id": 1, "revision": 1, "paused": False, "entries": []}]
        self.desk["sessions"].append({"id": "w", "agent_id": "coder", "state": "idle", "name": "Worker",
                                      "message_budget": {"used": 2, "limit": 10, "remaining": 8}})
        self.desk["needs_you"] = []
        self.desk.pop("grouped_needs", None)
        self.open("#/inbox")
        expect(self.page.locator("#sec-limits")).to_be_hidden()
        self.assertNotIn("wake", self.visible().lower())
        self.open("#/session/w")
        expect(self.page.locator("#sv-head")).to_be_visible()
        self.assertNotIn("wakes", self.visible().lower())
        self.desk["sessions"][-1]["message_budget"] = {"used": 10, "limit": 10, "remaining": 0}
        self.open("#/session/w")
        expect(self.page.locator("#sv-head")).to_be_visible()
        expect(self.page.locator("#sv-head .sv-facts .chip").first).to_be_visible()
        self.page.wait_for_function("""async () => {
          const {sv} = await import('/ui/modules/session.js');
          return sv.detail?.session?.id === 'w' && sv.detail.session.message_budget?.remaining === 0;
        }""")
        self.assertNotIn("wakes used up", self.page.locator("#sv-head").text_content())
        self.desk["sessions"][-1]["message_budget"] = {"used": 2, "limit": 10, "remaining": 8}
        self.open("#/projects/1")
        self.open_project_tab("Routines")
        expect(self.page.locator("#project-queues .queue-lane")).to_have_count(0)
        self.open("#/agents/coder")
        expect(self.page.locator("#ae-form")).to_be_visible()
        expect(self.page.get_by_role("heading", name="Per-project queues")).to_have_count(0)
        self.coder["mode"] = "standing"
        self.open("#/inbox")
        self.open("#/agents/coder")
        expect(self.page.get_by_role("heading", name="Per-project queues")).to_have_count(1)
        self.coder["mode"] = "fresh"
        self.desk["standing_queues"][0]["paused"] = True
        self.open("#/inbox")
        self.open("#/agents/coder")
        expect(self.page.get_by_role("heading", name="Per-project queues")).to_have_count(0)
        recovery = self.page.locator("details.technical", has_text="Paused older queue")
        expect(recovery).to_have_count(1)
        self.assertNotIn("Resume queue", self.visible())
        recovery.locator("summary").first.click()
        expect(recovery.get_by_role("button", name="Resume queue")).to_be_visible()
        self.desk["standing_queues"][0]["paused"] = False
        self.open("#/")
        self.assertNotIn("Nightly audit", self.visible())
        self.assertNotIn("Delete watch", self.visible())
        self.open("#/settings/advanced")
        expect(self.page.locator("#watches-list")).to_contain_text("T-7")
        expect(self.page.get_by_role("heading", name="Assistant watches")).to_be_visible()
        expect(self.page.get_by_role("heading", name="Assistant check-ins")).to_be_visible()
        expect(self.page.get_by_role("checkbox", name="Allow automatic check-ins")).to_be_checked()
        self.assertNotIn("10 automatic wakes", self.visible())
        self.assert_folded("At most 20 active watches")
        self.assertNotIn("separate from how often", self.folded())
        expect(self.page.locator("#schedule-list")).not_to_be_visible()

    def test_blocking_budget_appears_in_inbox_limits(self):
        cards = card_fixtures()
        self.desk.pop("grouped_needs", None)
        self.desk["needs_you"] = [cards["message_budget"], cards["watch_budget"]]
        self.open("#/inbox")
        limits = self.page.locator("#sec-limits")
        expect(limits).to_be_visible()
        limits.locator("#limits-title").click()
        expect(limits.locator(".need-message-budget")).to_contain_text("10")
        expect(limits.locator(".need-watch-budget")).to_be_visible()
        card = limits.locator(".need-watch-budget")
        card.get_by_role("button", name="Keep paused").click()
        expect(card).to_contain_text("Kept paused")
        card.get_by_role("button", name="Allow 10 more").click()
        self.assertEqual(self.bodies["/api/watches/budget/acknowledge"], {"decision_id": "dw"})
        self.assertNotIn("watch budget", self.visible().lower())
        self.assertNotIn("message budget", self.visible().lower())

    def test_agent_page_folds_cli_flags(self):
        self.open("#/agents/coder")
        preview = self.page.locator("#ae-preview .ae-preview")
        expect(preview).to_be_visible()
        flags = preview.locator("[data-technical] .pv-flags")
        expect(flags).to_have_count(1)
        expect(flags).to_be_hidden()
        self.assertNotIn("--add-dir", preview.inner_text())
        preview.locator("[data-technical] summary").first.click()
        expect(flags).to_be_visible()
        expect(flags).to_contain_text("--add-dir")

    def test_unknown_tier_hint_is_friendly_and_keeps_the_literal(self):
        self.context.add_init_script(
            "localStorage.setItem('krino.compose.v2', JSON.stringify({brief: 'x', model: 'tier:turbo'}))")
        self.open()
        self.page.locator("#btn-new").click()
        picker = self.page.locator("#new-form .model-picker")
        expect(picker.locator("select")).to_have_value("tier:turbo")
        self.assertNotIn("(not valid)", picker.locator("select option:checked").inner_text())
        expect(picker.get_by_role("status")).to_contain_text('Unknown model tier "turbo". Available tiers: fast, workhorse, frontier.')
        expect(self.page.locator("#nw-start")).to_be_disabled()

    def test_legacy_posts_hint_says_what_both_forms_do(self):
        self.open("#/missions")
        hint = self.page.locator("#legacy-posts > .hint")
        self.assertNotIn("New posts go to a project", hint.text_content())
        self.assertIn("shared", hint.text_content())
        self.assertIn("Channel", hint.text_content())
        expect(self.page.locator("#unscoped-post-form")).to_have_count(1)

    def test_checklist_never_shows_raw_kind_keys(self):
        cards = card_fixtures()
        self.desk["needs_you"] = [cards["gate"], cards["routine"]]
        self.desk["grouped_needs"] = [{
            "group_id": "task:7", "kind": "mission", "task_id": 7, "code": "T-7", "title": "Seven", "session_ids": ["asst"],
            "items": [cards["gate"], cards["routine"]],
            "checklist": [{"step": 1, "kind": "workflow_gate", "ref": "d1", "label": "Decide at gate review in Ship it"},
                          {"step": 2, "kind": "routine_paused", "ref": "1", "label": "Routine Nightly paused after 3 failures"},
                          {"step": 3, "kind": "brand_new_kind", "ref": "x", "label": "Something new"}]}]
        self.desk["routines"] = [{"id": 1, "name": "Nightly", "revision": 2, "enabled": False}]
        self.open("#/inbox")
        expect(self.page.locator("#needs-list")).to_contain_text("Seven")
        shown = self.page.locator("#needs-list .step-kind").all_inner_texts()
        self.assertEqual(len(shown), 3)
        for tag in shown:
            for raw in ("workflow gate", "routine paused", "brand new kind", "_"):
                self.assertNotIn(raw, tag.lower())

    def test_other_tab_send_and_changed_conversation_say_where_recovery_is(self):
        self.open("#/inbox")
        text = self.page.evaluate("""async () => {
          const c = await import('/ui/modules/composer.js');
          return [c.QUEUE_ERROR_TEXT?.CONVERSATION_CHANGED || '', c.QUEUE_ERROR_TEXT?.QUEUE_ACK_UNKNOWN || '',
                  c.QUEUE_ERROR_TEXT?.QUEUE_STEER_UNSAFE || '', c.sendConversationExists()];
        }""")
        self.assertIn("message box it was sent from", text[0])
        self.assertNotIn("earlier conversation", text[0])
        self.assertIn("on hold", text[1])
        self.assertIn("Resolve that first", text[1])
        self.assertIn("already exists", text[3])
        self.assertNotIn("back in the message box", text[3])
        for message in text[1:3]:
            self.assertNotRegex(message, "acknowledgement|delivery reference")
            self.assertTrue(message)


if __name__ == "__main__":
    unittest.main()
