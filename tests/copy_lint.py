"""Guardrail: ordinary operator-visible copy must not use internal jargon."""

import re
import unittest
from html.parser import HTMLParser
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

BANNED = re.compile(
    r"--add-dir|--deny-tool"
    r"|read_answers|update_workflow|publish_questions"
    r"|workflow_gate|dir_access|message_budget|watch_budget"
    r"|\breceipts?\b|\blanes?\b|\bworker routes?\b|\broot queues?\b|\bnative sessions?\b|\bharness(?:es)?\b"
    r"|\bAction Required\b|\bSteer now\b|\bUp next\b",
    re.I,
)
MARKER = "copy-lint: technical"
SELECTOR_CALLS = {
    "$", "$$", "querySelector", "querySelectorAll", "closest", "matches", "api", "fetch",
    "getAttribute", "setAttribute", "hasAttribute", "removeAttribute", "import",
}
ATTR_KEYS = {"class", "id", "href", "for", "name", "type", "role", "src", "rel"}
COMPARE = {"===", "!==", "==", "!="}


def banned_hits(text):
    return [m.group(0) for m in BANNED.finditer(text)]


def tokenize_js(src):
    """Yield (kind, value, line) for strings, comments and punctuation/identifiers."""
    out = []
    i, n, line = 0, len(src), 1

    def prev_allows_regex():
        for kind, val, _ in reversed(out):
            if kind == "comment":
                continue
            if kind == "str":
                return False
            return val in "(,=:[!&|?{};+-*%<>~^" or val in ("return", "typeof", "case", "=>")
        return True

    def read_template(start, ln):
        j, buf = start, []
        while j < n and src[j] != "`":
            c = src[j]
            if c == "\\":
                buf.append(src[j:j + 2])
                ln += src[j:j + 2].count("\n")
                j += 2
            elif c == "$" and src[j + 1:j + 2] == "{":
                out.append(("str", "".join(buf), ln))
                buf = []
                depth, j = 1, j + 2
                body_start, body_line = j, ln
                while j < n and depth:
                    if src[j] == "{":
                        depth += 1
                    elif src[j] == "}":
                        depth -= 1
                    elif src[j] == "\n":
                        ln += 1
                    elif src[j] in "'\"`":
                        q = src[j]
                        j += 1
                        while j < n and src[j] != q:
                            if src[j] == "\\":
                                j += 1
                            elif src[j] == "\n":
                                ln += 1
                            j += 1
                    j += 1
                sub = tokenize_js(src[body_start:j - 1])
                out.extend((k, v, l + body_line - 1) for k, v, l in sub)
            else:
                if c == "\n":
                    ln += 1
                buf.append(c)
                j += 1
        out.append(("str", "".join(buf), ln))
        return j + 1, ln

    while i < n:
        c = src[i]
        if c == "\n":
            line += 1
            i += 1
        elif c.isspace():
            i += 1
        elif src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            out.append(("comment", src[i:j], line))
            i = j
        elif src.startswith("/*", i):
            j = src.find("*/", i + 2)
            j = n if j < 0 else j + 2
            out.append(("comment", src[i:j], line))
            line += src[i:j].count("\n")
            i = j
        elif c in "'\"":
            j, buf = i + 1, []
            while j < n and src[j] != c and src[j] != "\n":
                if src[j] == "\\":
                    buf.append(src[j:j + 2])
                    j += 1
                else:
                    buf.append(src[j])
                j += 1
            out.append(("str", "".join(buf), line))
            i = j + 1
        elif c == "`":
            i, line = read_template(i + 1, line)
        elif c == "/" and prev_allows_regex():
            j, in_class = i + 1, False
            while j < n and (src[j] != "/" or in_class) and src[j] != "\n":
                if src[j] == "\\":
                    j += 1
                elif src[j] == "[":
                    in_class = True
                elif src[j] == "]":
                    in_class = False
                j += 1
            out.append(("regex", src[i:j + 1], line))
            i = j + 1
        elif c.isalnum() or c in "_$":
            j = i
            while j < n and (src[j].isalnum() or src[j] in "_$"):
                j += 1
            out.append(("id", src[i:j], line))
            i = j
        else:
            for op in ("===", "!==", "=>"):
                if src.startswith(op, i):
                    out.append(("p", op, line))
                    i += len(op)
                    break
            else:
                if src.startswith(("==", "!="), i):
                    out.append(("p", src[i:i + 2], line))
                    i += 2
                else:
                    out.append(("p", c, line))
                    i += 1
    return out


def has_top_level_comma(tokens):
    depth = 0
    for _, (kind, val, _) in tokens:
        if kind != "p":
            continue
        if val in "([{":
            depth += 1
        elif val in ")]}":
            depth -= 1
        elif val == "," and depth == 0:
            return True
    return False


def js_visible_strings(src):
    """Return (line, value) for strings rendered to the operator, minus exempt ones."""
    toks = tokenize_js(src)
    marked = {l for k, v, l in toks if k == "comment" and MARKER in v}
    sig = [(idx, t) for idx, t in enumerate(toks) if t[0] != "comment"]
    result = []
    stack = []  # (is_technical, is_selector_call) per open paren
    for pos, (_, (kind, val, line)) in enumerate(sig):
        if kind == "p" and val == "(":
            before = sig[pos - 1][1] if pos else ("p", "", 0)
            name = before[1] if before[0] == "id" else ""
            stack.append((name == "technicalDetails", name in SELECTOR_CALLS, pos))
            continue
        if kind == "p" and val == ")":
            if stack:
                stack.pop()
            continue
        if kind != "str" or not val.strip():
            continue
        if line in marked or any(t and has_top_level_comma(sig[opening + 1:pos]) for t, _, opening in stack):
            continue
        if val.startswith("/api/"):
            continue  # internal API path
        prev = sig[pos - 1][1] if pos else ("p", "", 0)
        nxt = sig[pos + 1][1] if pos + 1 < len(sig) else ("p", "", 0)
        after_open = stack and stack[-1][1] and prev == ("p", "(", prev[2])
        if after_open:
            continue
        if nxt[0] == "p" and nxt[1] == ":" and prev[0] == "p" and prev[1] in "{,":
            continue  # object key
        if prev == ("id", "case", prev[2]) or (prev[0] == "p" and prev[1] in COMPARE) or (nxt[0] == "p" and nxt[1] in COMPARE):
            continue  # match key
        if prev[0] == "p" and prev[1] == "[" and pos >= 2 and sig[pos - 2][1][0] in ("id", "p") and (
            (sig[pos - 2][1][0] == "id" and sig[pos - 2][1][1] not in {"return","of","yield","in","throw"}) or sig[pos - 2][1][1] in ")]"
        ) and nxt == ("p", "]", nxt[2]):
            continue  # property access
        if prev[0] == "p" and prev[1] == ":" and pos >= 2 and sig[pos - 2][1][0] in ("id", "str") and (
            sig[pos - 2][1][1].strip("'\"") in ATTR_KEYS and stack and sig[stack[-1][2]-1][1][1] == "h"
        ):
            continue
        result.append((line, val))
    return result


class HtmlCopy(HTMLParser):
    VISIBLE_ATTRS = {"title", "placeholder", "aria-label", "alt", "value", "label"}

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.stack = []
        self.found = []

    def handle_starttag(self, tag, attrs):
        if tag in ("br", "img", "input", "meta", "link", "hr"):
            self.attrs_check(tag, attrs, self.hidden_body())
            return
        self.stack.append((tag, attrs))
        self.attrs_check(tag, attrs, self.hidden_body())

    def hidden_body(self):
        return any(tag == "details" and any(a == "data-technical" for a,_ in attrs)
                   and not (i+1 < len(self.stack) and self.stack[i+1][0] == "summary")
                   for i,(tag,attrs) in enumerate(self.stack))

    def attrs_check(self, tag, attrs, tech):
        if tech:
            return
        for k, v in attrs:
            if k in self.VISIBLE_ATTRS and v:
                self.found.append((self.getpos()[0], v))

    def handle_endtag(self, tag):
        for i in range(len(self.stack) - 1, -1, -1):
            if self.stack[i][0] == tag:
                del self.stack[i:]
                break

    def handle_data(self, data):
        tags = [t for t, _ in self.stack]
        if "script" in tags or "style" in tags or not data.strip():
            return
        if self.hidden_body():
            return
        self.found.append((self.getpos()[0], data.strip()))


def html_visible_text(src):
    p = HtmlCopy()
    p.feed(src)
    return p.found


def rust_need_label_strings(src):
    start = src.find("fn need_label(")
    if start < 0:
        raise ValueError("need_label function missing")
    depth, i = 0, src.index("{", start)
    begin = i
    tokens = re.compile(r'"(?:\\.|[^"\\])*"|//[^\n]*|/\*[\s\S]*?\*/|[{}]')
    for token in tokens.finditer(src, begin):
        i = token.start()
        if token[0] == "{":
            depth += 1
        elif token[0] == "}":
            depth -= 1
            if depth == 0:
                break
    else:
        raise ValueError("unterminated need_label function")
    body = src[begin:i]
    base = src.count("\n", 0, begin) + 1
    out = []
    marked = {base + body.count("\n",0,m.start()) for m in tokens.finditer(body) if m[0].startswith(("//","/*")) and MARKER in m[0]}
    for m in tokens.finditer(body):
        if not m[0].startswith('"'):
            continue
        if re.match(r"\s*=>", body[m.end():]):
            continue  # match pattern, not copy
        line = base + body.count("\n", 0, m.start())
        if line in marked:
            continue
        out.append((line, m[0][1:-1]))
    if not out:
        raise ValueError("need_label extracted no visible strings")
    return out


def violations():
    found = []
    for path, rows in [
        ("ui/index.html", html_visible_text((ROOT / "ui/index.html").read_text(encoding="utf-8"))),
        ("src/store/desk.rs", rust_need_label_strings((ROOT / "src/store/desk.rs").read_text(encoding="utf-8"))),
    ] + [
        (str(p.relative_to(ROOT)).replace("\\", "/"), js_visible_strings(p.read_text(encoding="utf-8")))
        for p in sorted((ROOT / "ui/modules").glob("*.js"))
    ]:
        for line, text in rows:
            for word in banned_hits(text):
                found.append(f"{path}:{line}: {word!r} in {text[:80]!r}")
    return found


class CopyGuardrail(unittest.TestCase):
    def test_summary_array_and_display_fields_remain_visible(self):
        js = "technicalDetails('lane', ['receipt']); function f(){return ['harness'];} for (x of ['receipt']){}; x={name:'worker route'};"
        self.assertEqual([w for _,v in js_visible_strings(js) for w in banned_hits(v)], ["lane","harness","receipt","worker route"])
        html = '<details data-technical><summary><span title="lane">receipt</span></summary>root queue</details>'
        self.assertEqual([v for _,v in html_visible_text(html)],["lane","receipt"])

    def test_rust_urls_are_not_comment_markers_and_missing_body_fails(self):
        text = 'fn need_label(c: &Value) -> String { "https://example.test/receipt // copy-lint: technical".into() }'
        self.assertEqual([w for _,v in rust_need_label_strings(text) for w in banned_hits(v)],["receipt"])
        for src in ("", "fn need_label(a: A) {"):
            with self.assertRaises(ValueError):
                rust_need_label_strings(src)
    def test_operator_copy_has_no_banned_tokens(self):
        self.assertEqual(violations(), [])

    def test_ordinary_visible_copy_is_scanned(self):
        src = "toast('Your receipt is ready'); h('p', null, `Worker is on the lane ${count}`);\n"
        words = [w for _, v in js_visible_strings(src) for w in banned_hits(v)]
        self.assertEqual(sorted(words, key=str.lower), ["lane", "receipt"])

    def test_plain_wording_passes(self):
        src = "toast('Saved. The mission is waiting for you.'); h('label', null, 'Krino');\n"
        self.assertEqual([w for _, v in js_visible_strings(src) for w in banned_hits(v)], [])

    def test_technical_disclosure_and_marked_literals_are_exempt(self):
        src = (
            "x = technicalDetails('Technical details', [h('p', null, 'lane workflow_gate')]);\n"
            "y = 'worker route'; // copy-lint: technical\n"
        )
        self.assertEqual([v for _, v in js_visible_strings(src)], ["Technical details"])
        html = '<details data-technical><p>root queue</p></details><p>root queue</p>'
        self.assertEqual([t for _, t in html_visible_text(html)], ["root queue"])

    def test_marker_text_inside_a_string_does_not_exempt(self):
        src = "toast('Check the lane // copy-lint: technical');\n"
        self.assertEqual([w for _, v in js_visible_strings(src) for w in banned_hits(v)], ["lane"])

    def test_marker_does_not_spread_to_other_lines(self):
        src = "a = 1; // copy-lint: technical\ntoast('Up next');\n"
        self.assertEqual([v for _, v in js_visible_strings(src)], ["Up next"])

    def test_internal_identifiers_are_not_copy_but_rendered_text_is(self):
        src = (
            "if (card.kind === 'workflow_gate') x = { 'dir_access': 1, message_budget: 2 };\n"
            "label = KINDS['watch_budget']; $('.lane'); api('/api/receipt');\n"
            "toast('workflow_gate');\n"
        )
        self.assertEqual([v for _, v in js_visible_strings(src)], ["workflow_gate"])

    def test_need_label_strings_are_scanned(self):
        src = 'fn need_label(card: &Value) -> String {\n    format!("Open the receipt for {}", x)\n}\n'
        self.assertEqual([t for _, t in rust_need_label_strings(src)], ["Open the receipt for {}"])

    def test_nested_commas_do_not_exempt_the_visible_summary(self):
        cases = (
            "technicalDetails(h('b', null, 'Summary receipt'), [h('p', null, 'lane')]);",
            "technicalDetails(f(a, b) + 'receipt', ['lane']);",
            "technicalDetails(`Summary ${f(a, b)} receipt`, ['lane']);",
            "technicalDetails([1, 2].join('') + 'receipt', ['lane']);",
        )
        for src in cases:
            words = [w for _, v in js_visible_strings(src) for w in banned_hits(v)]
            self.assertIn("receipt", words, src)
            self.assertNotIn("lane", words, src)

    def test_genuine_technical_body_argument_stays_exempt(self):
        src = "technicalDetails('Technical details', [h('p', null, 'lane workflow_gate')]);"
        self.assertEqual([w for _, v in js_visible_strings(src) for w in banned_hits(v)], [])

    def test_need_label_without_extracted_strings_fails(self):
        for src in (
            "fn need_label(c: &Value) -> String { unreachable!() }",
            'fn need_label(c: &Value) -> String { match k { "a" => x, _ => y } }',
        ):
            with self.assertRaises(ValueError):
                rust_need_label_strings(src)

    def test_need_label_match_patterns_are_not_copy(self):
        src = 'fn need_label(card: &Value) -> String {\n    match k { "workflow_gate" => format!("Decide at {}", x), _ => "lane".into() }\n}\n'
        self.assertEqual([t for _, t in rust_need_label_strings(src)], ["Decide at {}", "lane"])


if __name__ == "__main__":
    unittest.main()
