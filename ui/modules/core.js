import { focusAsk, sv } from './session.js';
import { renderConn, renderLoadError } from './shell.js';
import { adState, mockM4 } from './views.js';
import { activityText, compose, openTask, workflows } from './work.js';

// Krino desk core: shared state, DOM helpers, API client and polling. Vanilla ES modules, no framework, no build step.

// Agent output is untrusted: server text only ever reaches the DOM as text nodes.

export const $ = (sel, root = document) => root.querySelector(sel);
export const $$ = (sel, root = document) => Array.from(root.querySelectorAll(sel));
export const enc = encodeURIComponent;
export const sigOf = (...parts) => JSON.stringify(parts);

export const params = new URLSearchParams(location.search);
export const MOCK = params.has('mock') && params.get('mock') !== '0';
export const TOKEN_KEY = 'krino.token';
export const K = {
  drafts: 'krino.drafts.v1',
  compose: 'krino.compose.v2',
  workspace: 'krino.workspace',
  project: 'krino.project',
  tab: 'krino.tab',
  hideTools: 'krino.hideTools',
  enterSends: 'krino.enterSends',
  inspector: 'krino.inspector',
  technicalOpen: 'krino.technicalOpen',
  legacySchedules: 'krino.legacySchedules',
  firstUse: 'krino.firstUse',
};
export const isWindows = () => /Win/i.test(navigator.platform || navigator.userAgent || '');
export const POLL_MS = 2000;
export const POLL_HIDDEN_MS = 10000;

function legacyKey(key) {
  // The key before the `krino.` prefix was added: the bare name
  // (e.g. `token` for `krino.token`). The old code rebuilt the very
  // same key (`krino.${key.slice(6)}`), so writeStorage deleted the
  // value it had just written — every `krino.*` write, including the
  // operator token in sessionStorage, silently vanished, and a real
  // page reload signed the desk out.
  return key.startsWith('krino.') ? key.slice(6) : null;
}

function readStorage(storage, key) {
  const raw = storage.getItem(key);
  if (raw != null) return raw;
  const legacy = legacyKey(key);
  if (!legacy) return null;
  const previous = storage.getItem(legacy);
  if (previous == null) return null;
  storage.setItem(key, previous);
  storage.removeItem(legacy);
  return previous;
}

function writeStorage(storage, key, value) {
  storage.setItem(key, value);
  const legacy = legacyKey(key);
  if (legacy) storage.removeItem(legacy);
}

function deleteStorage(storage, key) {
  storage.removeItem(key);
  const legacy = legacyKey(key);
  if (legacy) storage.removeItem(legacy);
}

export const ls = {
  get(key, fallback = null) {
    try { const raw = readStorage(localStorage, key); return raw == null ? fallback : JSON.parse(raw); } catch { return fallback; }
  },
  set(key, value) { try { writeStorage(localStorage, key, JSON.stringify(value)); } catch { /* storage unavailable */ } },
  del(key) { try { deleteStorage(localStorage, key); } catch { /* storage unavailable */ } },
};

// Cross-module wiring: the router registers itself here so views never import it back.
export const route = { view: 'home' };
export const hooks = { render() {}, authFailed() {} };
export const render = () => hooks.render();

// ---------- DOM helpers ----------

export const PROP_KEYS = new Set(['value', 'checked', 'disabled', 'hidden', 'open', 'selected', 'indeterminate', 'tabIndex']);

export function h(tag, attrs, ...kids) {
  const el = document.createElement(tag);
  if (attrs) {
    for (const key of Object.keys(attrs)) {
      const v = attrs[key];
      if (v == null || v === false) continue;
      if (key === 'class') el.className = v;
      else if (key === 'text') el.textContent = v;
      else if (key === 'dataset') Object.assign(el.dataset, v);
      else if (key.startsWith('on') && typeof v === 'function') el.addEventListener(key.slice(2), v);
      else if (PROP_KEYS.has(key)) el[key] = v;
      else el.setAttribute(key, v === true ? '' : String(v));
    }
  }
  return add(el, kids);
}

export function add(el, kids) {
  for (const kid of kids) {
    if (kid == null || kid === false || kid === true) continue;
    if (Array.isArray(kid)) add(el, kid);
    else if (kid instanceof Node) el.appendChild(kid);
    else el.appendChild(document.createTextNode(String(kid)));
  }
  return el;
}

// Constant icon markup only; never interpolate data into these strings.
export const ICON = {
  logo: '<circle cx="8" cy="8.5" r="2.3"/><circle cx="16" cy="8.5" r="2.3"/><circle cx="12" cy="16" r="2.3"/><path d="M10.3 8.5h3.4M9.2 10.5l1.7 3.4M14.8 10.5l-1.7 3.4"/>',
  menu: '<path d="M4 6h16M4 12h16M4 18h16"/>',
  board: '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M9 4v16M15 4v16"/>',
  team: '<circle cx="9" cy="8" r="3.2"/><path d="M2 20v-1a5 5 0 0 1 5-5h4a5 5 0 0 1 5 5v1M16 5a3.2 3.2 0 0 1 0 6.4M18 14a5 5 0 0 1 4 5v1"/>',
  code: '<path d="m8 6-6 6 6 6m8-12 6 6-6 6M14 3l-4 18"/>',
  file: '<path d="M6 3h8l4 4v14H6zM14 3v5h4M9 13h6m-6 4h6"/>',
  plus: '<path d="M12 5v14M5 12h14"/>',
  x: '<path d="M6.5 6.5l11 11M17.5 6.5l-11 11"/>',
  check: '<path d="M5 12.5l4.2 4.2L19 7"/>',
  gear: '<path d="M18.7 10L21.5 10.5V13.5L18.7 14L18.2 15.3L19.8 17.6L17.6 19.8L15.3 18.2L14 18.7L13.5 21.5H10.5L10 18.7L8.7 18.2L6.4 19.8L4.2 17.6L5.8 15.3L5.3 14L2.5 13.5V10.5L5.3 10L5.8 8.7L4.2 6.4L6.4 4.2L8.7 5.8L10 5.3L10.5 2.5H13.5L14 5.3L15.3 5.8L17.6 4.2L19.8 6.4L18.2 8.7Z"/><circle cx="12" cy="12" r="3"/>',
  message: '<path d="M5 5.5h14a1.5 1.5 0 0 1 1.5 1.5v8.5A1.5 1.5 0 0 1 19 17h-8l-4.5 3.5V17H5a1.5 1.5 0 0 1-1.5-1.5V7A1.5 1.5 0 0 1 5 5.5z"/>',
  terminal: '<rect x="3" y="4.5" width="18" height="15" rx="2.5"/><path d="M7.5 9.5l3 2.5-3 2.5M13 15h4"/>',
  stop: '<rect x="6.5" y="6.5" width="11" height="11" rx="2"/>',
  play: '<path d="M8 5.8v12.4a.6.6 0 0 0 .9.5l10-6.2a.6.6 0 0 0 0-1L8.9 5.3a.6.6 0 0 0-.9.5z"/>',
  resume: '<path d="M19.5 12a7.5 7.5 0 1 1-2.2-5.3"/><path d="M19.5 4.5v4.2h-4.2"/>',
  external: '<path d="M13.5 4.5h6v6M19.5 4.5l-8 8M17.5 13.5v4.5a1.5 1.5 0 0 1-1.5 1.5H6a1.5 1.5 0 0 1-1.5-1.5V8A1.5 1.5 0 0 1 6 6.5h4.5"/>',
  alert: '<path d="M12 4.2l8.6 15H3.4z"/><path d="M12 10v4M12 16.8v.2"/>',
  question: '<circle cx="12" cy="12" r="8.5"/><path d="M9.6 9.6a2.5 2.5 0 1 1 3.4 2.3c-.6.3-1 .8-1 1.5v.4M12 16.6v.2"/>',
  bell: '<path d="M6.5 16.5v-5a5.5 5.5 0 0 1 11 0v5l1.5 1.5H5z"/><path d="M10 20.5a2 2 0 0 0 4 0"/>',
  pause: '<circle cx="12" cy="12" r="8.5"/><path d="M10 9v6M14 9v6"/>',
  clock: '<circle cx="12" cy="12" r="8.5"/><path d="M12 7.5V12l3 2"/>',
  branch: '<circle cx="7" cy="6" r="2"/><circle cx="7" cy="18" r="2"/><circle cx="17" cy="7.5" r="2"/><path d="M7 8v8M17 9.5c0 4-3.5 4.5-8.6 7.4"/>',
  pr: '<circle cx="7" cy="6" r="2"/><circle cx="7" cy="18" r="2"/><circle cx="17" cy="18" r="2"/><path d="M7 8v8M17 16v-6.5A2.5 2.5 0 0 0 14.5 7H11M12.8 5L11 7l1.8 2"/>',
  ticket: '<path d="M4 7.5h16v3a1.8 1.8 0 0 0 0 3.5v3H4v-3a1.8 1.8 0 0 0 0-3.5z"/><path d="M14.5 8v1.5M14.5 11.5v1M14.5 14.5V16"/>',
  checks: '<circle cx="12" cy="12" r="8.5"/><path d="M8.5 12.2l2.4 2.4 4.6-5"/>',
  chevR: '<path d="M9.5 6l6 6-6 6"/>',
  arrowR: '<path d="M5 12h13M13 7l5 5-5 5"/>',
  arrowL: '<path d="M19 12H6M11 7l-5 5 5 5"/>',
  arrowDown: '<path d="M12 5v13M7 13l5 5 5-5"/>',
  search: '<circle cx="11" cy="11" r="6.2"/><path d="M15.6 15.6l4 4"/>',
  trash: '<path d="M5 7h14M10 7V5.2h4V7M7 7l.9 12.2a1 1 0 0 0 1 .8h6.2a1 1 0 0 0 1-.8L17 7"/>',
  tool: '<path d="M15.5 4.5a4.5 4.5 0 0 0-4.2 6.1l-6.6 6.6a1.9 1.9 0 0 0 2.7 2.7l6.6-6.6a4.5 4.5 0 0 0 6.1-4.2l-2.6 2.6-2.4-.5-.5-2.4z"/>',
  inbox: '<path d="M4 13.5L6.2 6h11.6l2.2 7.5V18a1.5 1.5 0 0 1-1.5 1.5h-13A1.5 1.5 0 0 1 4 18z"/><path d="M4 13.5h4.5l1 2h5l1-2H20"/>',
  sparkle: '<path d="M12 3.5l1.9 5.1 5.1 1.9-5.1 1.9-1.9 5.1-1.9-5.1L5 10.5l5.1-1.9z"/><path d="M18.5 16v4M16.5 18h4"/>',
  calendar: '<rect x="4" y="5.5" width="16" height="14.5" rx="2"/><path d="M4 10h16M8.5 3.5v4M15.5 3.5v4"/>',
  book: '<path d="M5 18.5V5.5a2 2 0 0 1 2-2h12v13H7a2 2 0 0 0-2 2zm0 0a2 2 0 0 0 2 2h12"/>',
  user: '<circle cx="12" cy="8.5" r="3.5"/><path d="M5.5 20a6.5 6.5 0 0 1 13 0"/>',
  bot: '<rect x="4.5" y="8" width="15" height="11" rx="3"/><path d="M12 4.5V8M9.5 12.5v1M14.5 12.5v1M9.5 16.2h5"/>',
  flow: '<rect x="3.5" y="4" width="7" height="5.5" rx="1.5"/><rect x="13.5" y="14.5" width="7" height="5.5" rx="1.5"/><path d="M7 9.5v3.5a2 2 0 0 0 2 2h4.5"/>',
  minus: '<path d="M7 12h10"/>',
  excl: '<path d="M12 7v6.5M12 17v.3"/>',
  dot: '<circle cx="12" cy="12" r="2.5"/>',
  layers: '<path d="M12 4l8 4-8 4-8-4z"/><path d="M4 12l8 4 8-4M4 16l8 4 8-4"/>',
  mail: '<rect x="3.5" y="5.5" width="17" height="13" rx="2"/><path d="M4 7l8 6 8-6"/>',
  task: '<rect x="4" y="4" width="16" height="16" rx="3"/><path d="M8 12l2.8 2.8L16 9.5"/>',
  folder: '<path d="M3.5 7.5A1.5 1.5 0 0 1 5 6h4.2l1.8 2H19a1.5 1.5 0 0 1 1.5 1.5v8A1.5 1.5 0 0 1 19 19H5a1.5 1.5 0 0 1-1.5-1.5z"/>',
  cpu: '<rect x="6.5" y="6.5" width="11" height="11" rx="2"/><path d="M9.5 3.5v3M14.5 3.5v3M9.5 17.5v3M14.5 17.5v3M3.5 9.5h3M3.5 14.5h3M17.5 9.5h3M17.5 14.5h3"/>',
  shield: '<path d="M12 3.5l7 2.8v5.2c0 4.3-2.9 7.6-7 9-4.1-1.4-7-4.7-7-9V6.3z"/>',
  info: '<circle cx="12" cy="12" r="8.5"/><path d="M12 11v5M12 8v.2"/>',
  plug: '<path d="M9 3.5v4M15 3.5v4"/><path d="M6.5 7.5h11v3.2a5.5 5.5 0 0 1-11 0z"/><path d="M12 16.2v4.3"/>',
  server: '<rect x="4" y="4.5" width="16" height="6" rx="1.6"/><rect x="4" y="13.5" width="16" height="6" rx="1.6"/><path d="M7.5 7.5h.1M7.5 16.5h.1M11 7.5h5.5M11 16.5h5.5"/>',
  pack: '<path d="M12 3.5l8 4.4v8.2l-8 4.4-8-4.4V7.9z"/><path d="M4 7.9l8 4.4 8-4.4M12 12.3v8.2"/>',
  send: '<path d="M20.5 3.5L3.6 10.4l6.6 3 3 6.6z"/><path d="M20.5 3.5l-10.3 9.9"/>',
  download: '<path d="M12 4v11M7.5 10.6L12 15l4.5-4.4"/><path d="M5 19.5h14"/>',
  archive: '<rect x="3.5" y="4.5" width="17" height="4.2" rx="1.2"/><path d="M5 8.7V18a1.5 1.5 0 0 0 1.5 1.5h11A1.5 1.5 0 0 0 19 18V8.7M10 12.5h4"/>',
  star: '<path d="M12 4l2.4 5 5.4.7-4 3.8 1 5.4L12 16.3 7.2 18.9l1-5.4-4-3.8 5.4-.7z"/>',
  edit: '<path d="M4.5 19.5h4l10.2-10.2a2 2 0 0 0-2.8-2.8L5.7 16.7l-1.2 2.8z"/><path d="M14.3 7.9l2.8 2.8"/>',
};
export const SVG_NS = 'http://www.w3.org/2000/svg';
export const iconNodes = new Map();

export function icon(name, cls) {
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('aria-hidden', 'true');
  svg.setAttribute('focusable', 'false');
  svg.setAttribute('class', cls ? `ico ${cls}` : 'ico');
  if (!iconNodes.has(name)) {
    const parsed = new DOMParser().parseFromString(`<svg xmlns="${SVG_NS}">${ICON[name] || ''}</svg>`, 'image/svg+xml');
    iconNodes.set(name, Array.from(parsed.documentElement.children));
  }
  for (const node of iconNodes.get(name)) svg.appendChild(node.cloneNode(true));
  return svg;
}

// ---------- time and text ----------

export const store = { desk: null, deskPollSeq: 0, skew: 0, status: 'connecting', error: '', authFailed: false };
export const serverNow = () => Date.now() + store.skew;

export function toMs(ts) {
  if (ts == null || ts === '') return NaN;
  if (typeof ts === 'number') return ts < 1e12 ? ts * 1000 : ts;
  if (/^\d+$/.test(String(ts))) return toMs(Number(ts));
  return Date.parse(ts);
}

export function ago(ts) {
  const t = toMs(ts);
  if (!Number.isFinite(t)) return '';
  const diff = Math.round((serverNow() - t) / 1000);
  const future = diff < 0;
  const s = Math.abs(diff);
  let v;
  if (s < 45) return future ? 'in a moment' : 'just now';
  if (s < 3600) v = `${Math.max(1, Math.round(s / 60))}m`;
  else if (s < 86400) v = `${Math.round(s / 3600)}h`;
  else if (s < 86400 * 30) v = `${Math.round(s / 86400)}d`;
  else return new Date(t).toLocaleDateString(undefined, { month: 'short', day: 'numeric', year: 'numeric' });
  return future ? `in ${v}` : `${v} ago`;
}

export function timeEl(ts, cls) {
  const t = toMs(ts);
  if (!Number.isFinite(t)) return null;
  const d = new Date(t);
  return h('time', { class: cls, datetime: d.toISOString(), title: d.toLocaleString(), 'data-ts': String(t) }, ago(t));
}

export function clock(ts) {
  const t = toMs(ts);
  if (!Number.isFinite(t)) return '';
  const d = new Date(t);
  const today = new Date(serverNow()).toDateString() === d.toDateString();
  return today
    ? d.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' })
    : d.toLocaleString([], { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' });
}

export function clockEl(ts) {
  const t = toMs(ts);
  if (!Number.isFinite(t)) return null;
  const d = new Date(t);
  return h('time', { datetime: d.toISOString(), title: d.toLocaleString() }, clock(t));
}

export function duration(ms) {
  if (!Number.isFinite(ms) || ms < 0) return '';
  const s = Math.round(ms / 1000);
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${s % 60}s`;
  return `${Math.floor(m / 60)}h ${m % 60}m`;
}

export const firstLine = (s) => (String(s ?? '').split(/\r?\n/).find((l) => l.trim()) ?? '').trim();
export const truncate = (s, n) => { s = String(s ?? ''); return s.length > n ? `${s.slice(0, n - 1).trimEnd()}…` : s; };
export const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
export const cap = (s) => { s = String(s ?? ''); return s ? s[0].toUpperCase() + s.slice(1) : s; };
export const isLong = (s, lines = 7, chars = 600) => { s = String(s ?? ''); return s.length > chars || s.split('\n').length > lines; };
export const safeDecode = (s) => { try { return decodeURIComponent(s); } catch { return s; } };

export function basename(p) {
  const s = String(p ?? '').replace(/[\\/]+$/, '');
  const i = Math.max(s.lastIndexOf('/'), s.lastIndexOf('\\'));
  return i >= 0 ? s.slice(i + 1) : s;
}
export const normPath = (p) => String(p ?? '').replace(/\\/g, '/').replace(/\/+$/, '').toLowerCase();

export const caselessName = (value) => String(value ?? '')
  .normalize('NFKD')
  .replace(/^[\s\uFEFF]+|[\s\uFEFF]+$/gu, '')
  .toLowerCase()
  .replace(/[\u0300-\u036f\u1ab0-\u1aff\u1dc0-\u1dff\u20d0-\u20ff\ufe20-\ufe2f]/gu, '')
  .replace(/æ/g, 'ae')
  .replace(/Å|å/g, 'a')
  .replace(/ø/g, 'o')
  .replace(/ð/g, 'd')
  .replace(/þ/g, 'th')
  .replace(/ﬀ/g, 'ff')
  .replace(/ﬁ/g, 'fi')
  .replace(/ﬂ/g, 'fl')
  .replace(/ﬃ/g, 'ffi')
  .replace(/ﬄ/g, 'ffl')
  .replace(/ß|ẞ/g, 'ss')
  .replace(/ſ/g, 's')
  .replace(/ς/g, '\u03c3')
  .replace(/ı/g, 'i')
  .replace(/İ/g, 'i')
  .replace(/ϐ|β/g, '\u03b2')
  .replace(/ϑ|θ/g, '\u03b8')
  .replace(/Ϲ|Σ|ς|σ|ϲ/g, '\u03c3')
  .replace(/ϕ|Φ|φ/g, '\u03c6')
  .replace(/ᲀ/g, '\u0432')
  .replace(/ᲁ/g, '\u0434')
  .replace(/ᲂ/g, '\u043e')
  .replace(/ᲃ/g, '\u0441')
  .replace(/ᲄ|ᲅ/g, '\u0442')
  .replace(/ᲆ/g, '\u044a')
  .replace(/ᲇ/g, '\u0463')
  .replace(/ᲈ/g, '\ua64b');

export function safeUrl(u) {
  if (typeof u !== 'string' || !u) return null;
  try {
    const x = new URL(u);
    return (x.protocol === 'http:' || x.protocol === 'https:') && !x.username && !x.password ? x.href : null;
  } catch { return null; }
}
export const hostOf = (u) => { try { return new URL(u).host; } catch { return 'link'; } };
export const extLink = (url, label, cls) => h('a', { class: cls, href: url, target: '_blank', rel: 'noopener noreferrer' }, label ?? url);

// Minimal markdown: fenced code, lists, headings, `code`, **bold**, [label](https://..) and bare http(s) links.
export function md(text, cls = 'md') {
  const root = h('div', { class: cls });
  const lines = String(text ?? '').replace(/\r\n?/g, '\n').split('\n');
  let para = [];
  const flush = () => { if (para.length) { root.appendChild(h('p', null, inline(para.join('\n')))); para = []; } };
  const listRe = /^\s*(?:[-*•]|\d+[.)])\s+(.*)$/;
  for (let i = 0; i < lines.length;) {
    const line = lines[i];
    if (/^\s*```/.test(line)) {
      flush();
      const buf = [];
      i++;
      while (i < lines.length && !/^\s*```\s*$/.test(lines[i])) buf.push(lines[i++]);
      i++;
      root.appendChild(h('pre', null, h('code', null, buf.join('\n'))));
      continue;
    }
    if (listRe.test(line)) {
      flush();
      const ordered = /^\s*\d/.test(line);
      const list = h(ordered ? 'ol' : 'ul');
      let m;
      while (i < lines.length && (m = lines[i].match(listRe))) { list.appendChild(h('li', null, inline(m[1]))); i++; }
      root.appendChild(list);
      continue;
    }
    const heading = line.match(/^\s{0,3}#{1,6}\s+(.*)$/);
    if (heading) { flush(); root.appendChild(h('p', { class: 'md-h' }, inline(heading[1]))); i++; continue; }
    if (!line.trim()) { flush(); i++; continue; }
    para.push(line);
    i++;
  }
  flush();
  return root;
}

export function inline(s) {
  const frag = document.createDocumentFragment();
  const re = /(`[^`\n]+`)|(\*\*[^*\n]+\*\*)|(\[([^\]\n]+)\]\((https?:\/\/[^\s)]+)\))|(https?:\/\/[^\s<>"'`]+)/g;
  let last = 0;
  let m;
  while ((m = re.exec(s))) {
    if (m.index > last) frag.append(s.slice(last, m.index));
    if (m[1]) frag.append(h('code', null, m[1].slice(1, -1)));
    else if (m[2]) frag.append(h('strong', null, m[2].slice(2, -2)));
    else if (m[3]) { const url = safeUrl(m[5]); frag.append(url ? extLink(url, m[4]) : m[3]); }
    else if (m[6]) {
      let raw = m[6];
      const trail = raw.match(/[).,;:!?\]]+$/);
      if (trail) { raw = raw.slice(0, -trail[0].length); re.lastIndex -= trail[0].length; }
      const url = safeUrl(raw);
      frag.append(url ? extLink(url, raw) : raw);
    }
    last = re.lastIndex;
  }
  if (last < s.length) frag.append(s.slice(last));
  return frag;
}

// ---------- UI state (survives re-renders) ----------

export const ui = {
  msgOpen: new Set(),
  followOpen: new Set(),
  reassignOpen: new Set(),
  noteOpen: new Set(),
  formOpen: new Map(),
  inboxFilter: 'all',
  // A project the Inbox is scoped to for this visit only (a private project the picker never lists).
  inboxScope: '',
  listOpen: new Set(),
  done: new Map(),
  taskCache: new Map(),
  showStopped: false,
  showAllDone: false,
  showArchived: false,
  focusAsk: false,
  project: ls.get(K.project, '') || '',
  tab: ls.get(K.tab, 'board'),
  taskOpen: null,
};
export const expanded = new Set();
export const openState = new Map();
export const armed = new Map();

export function expandable(content, key, long) {
  if (!long) return content;
  const isOpen = expanded.has(key);
  const wrap = h('div', { class: isOpen ? 'clamp open' : 'clamp' }, content);
  const btn = h('button', { type: 'button', class: 'linkish more', 'aria-expanded': String(isOpen) }, isOpen ? 'Show less' : 'Show more');
  btn.addEventListener('click', (e) => {
    e.stopPropagation();
    const open = !wrap.classList.contains('open');
    wrap.classList.toggle('open', open);
    btn.textContent = open ? 'Show less' : 'Show more';
    btn.setAttribute('aria-expanded', String(open));
    if (open) expanded.add(key); else expanded.delete(key);
  });
  return h('div', null, wrap, btn);
}

export function details(key, defaultOpen, cls, summaryKids, bodyKids) {
  const open = openState.has(key) ? openState.get(key) : defaultOpen;
  const d = h('details', { class: cls, open }, h('summary', null, summaryKids), bodyKids);
  d.addEventListener('toggle', () => openState.set(key, d.open));
  return d;
}

// Drafts (answers, messages) live in localStorage so a re-render or reload never loses them.
let drafts = ls.get(K.drafts, {});
if (!drafts || typeof drafts !== 'object') drafts = {};
const oldInboxMessage = (key) => /^attention:.+:reply$|^settled:.+:send-back$/.test(key);
const legacyTextKey = (key) => key === 'ask' || (key.startsWith('msg:') && key.length > 4) || oldInboxMessage(key);
const messageDraft = (key) => /^(?:composer-refs:)?(?:ask$|msg:|inbox-msg:)/.test(key);
{
  const cutoff = Date.now() - 14 * 864e5;
  for (const [k, v] of Object.entries(drafts)) {
    if (!messageDraft(k) && !oldInboxMessage(k.replace(/^composer-refs:/, '')) &&
        (!v || typeof v !== 'object' || !(v.t > cutoff))) delete drafts[k];
  }
}
export function legacyMessageDraftCount() {
  return Object.keys(drafts).filter(legacyTextKey).length;
}
export function validDraftReference(value, r) {
  return r && ['agent', 'project', 'workflow', 'addon'].includes(r.kind) &&
    typeof r.id === 'string' && r.id && typeof r.label === 'string' && r.label &&
    Number.isInteger(r.start) && Number.isInteger(r.end) && r.start >= 0 && r.start < r.end && r.end <= value.length &&
    value.slice(r.start, r.end) === `@${r.label}`;
}
export function readLegacyMessageDrafts() {
  const found = [];
  for (const key of Object.keys(drafts).filter(legacyTextKey)) {
    const value = drafts[key]?.v;
    const refKey = `composer-refs:${key}`;
    const refs = Object.hasOwn(drafts, refKey) ? drafts[refKey]?.v : [];
    if (typeof value !== 'string' || !value || !Array.isArray(refs) || !refs.every(r => validDraftReference(value, r))) continue;
    found.push({ key, value, refs: refs.map(r => ({ ...r })) });
  }
  return found;
}
let draftTimer = 0;
let messageDraftScope = '';
export function selectMessageDraftScope(scope) { messageDraftScope = scope; }
export const scopedDraftKey = (key) => `krino.message-draft.${messageDraftScope}.${key}`;
export const scopedDraftName = (storageKey) => messageDraftScope && storageKey?.startsWith(scopedDraftKey(''))
  ? storageKey.slice(scopedDraftKey('').length) : '';
export const getDraft = (key) => messageDraft(key) ? (messageDraftScope ? ls.get(scopedDraftKey(key), null) : null) : drafts[key]?.v;
export function setDraft(key, value) {
  if (messageDraft(key)) {
    if (messageDraftScope) {
      if (value == null || value === '') localStorage.removeItem(scopedDraftKey(key));
      else localStorage.setItem(scopedDraftKey(key), JSON.stringify(value));
    }
    return;
  }
  if (value == null || value === '' || value === false) delete drafts[key];
  else drafts[key] = { v: value, t: Date.now() };
  clearTimeout(draftTimer);
  draftTimer = setTimeout(() => ls.set(K.drafts, drafts), 250);
}
export function clearDrafts(prefix) {
  for (const k of Object.keys(drafts)) if (k.startsWith(prefix)) delete drafts[k];
  ls.set(K.drafts, drafts);
}
window.addEventListener('pagehide', () => ls.set(K.drafts, drafts));

// ---------- API ----------

export class ApiError extends Error {
  constructor(status, code, message) { super(message); this.status = status; this.code = code; }
}

export const auth = { token: '', cookie: false, generation: 0 };
export const isSignedIn = () => MOCK || Boolean(auth.token || auth.cookie);
const pendingRuns = new Map();

export function retireConnection() {
  auth.generation++;
  pendingRuns.clear();
  clearTimeout(pollTimer);
  polling = pollAgain = false;
  Object.assign(store, { desk: null, status: 'connecting', error: '', skew: 0 });
}

// The run page and Home can subscribe to the same outstanding GET. Neither owns its lifetime.
export function readRun(id) {
  const key = sigOf(id, activeProject());
  const pending = pendingRuns.get(key);
  if (pending) return pending;
  const read = api('GET', `/api/workflow-runs/${enc(id)}`).finally(() => {
    if (pendingRuns.get(key) === read) pendingRuns.delete(key);
  });
  pendingRuns.set(key, read);
  return read;
}

export const linkTokenMatch = () => location.hash.match(/^#(?:.*[&?/])?token=([^&]*)/);
export function readToken() {
  const m = linkTokenMatch();
  if (m) {
    const t = safeDecode(m[1]);
    try { writeStorage(sessionStorage, TOKEN_KEY, t); } catch { /* storage unavailable */ }
    history.replaceState(null, '', `${location.pathname}${location.search}#/`);
    return t;
  }
  try { return readStorage(sessionStorage, TOKEN_KEY) || ''; } catch { return ''; }
}

export async function api(method, path, body, { keepalive = false, binary = false } = {}) {
  if (MOCK) return mockApi(method, path, body);
  const generation = auth.generation;
  const headers = { Accept: 'application/json' };
  if (auth.token) headers.Authorization = `Bearer ${auth.token}`;
  if (body !== undefined) headers['Content-Type'] = 'application/json';
  let res;
  try {
    res = await fetch(path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body), cache: 'no-store', credentials: 'same-origin', keepalive });
  } catch {
    throw new ApiError(0, 'unreachable', `${names().product} is not reachable. Is krino serve still running?`);

  }
  if (binary && res.ok) {
    const data = await res.blob();
    if (generation !== auth.generation) throw new ApiError(0, 'connection_changed', 'The connection changed during the download.');
    return data;
  }
  let text;
  try { text = await res.text(); }
  catch { throw new ApiError(0, 'unreachable', 'Response lost. Retry the pending action to recover the original result.'); }
  if (generation !== auth.generation) throw new ApiError(0, 'connection_changed', 'The connection changed before the request completed.');
  let data = null;
  if (text) { try { data = JSON.parse(text); } catch { data = null; } }
  if (res.ok && data == null) throw new ApiError(0, 'unreachable', 'Incomplete response. Retry the pending action to recover the original result.');
  if (!res.ok) {
    const err = data && data.error;
    if (res.status === 401) hooks.authFailed();
    const error = new ApiError(res.status, err?.code || `http_${res.status}`, err?.message || `${res.status} ${res.statusText || 'Request failed'}`);
    if (typeof err?.current_session_id === 'string') error.currentSessionId = err.current_session_id;
    throw error;
  }
  return data ?? {};
}

export const mock = { desk: null, session: null, knowledge: [], previews: {}, available: [], loading: null };

export async function fetchJson(url) {
  const r = await fetch(url, { cache: 'no-store' });
  if (!r.ok) throw new ApiError(r.status, 'mock_missing', `Mock file ${url} was not found`);
  return r.json();
}

export function loadMock() {
  mock.loading ||= Promise.all(['/dev/mock-desk.json', '/dev/mock-session.json', '/dev/mock-agents.json', '/dev/mock-addons.json', '/dev/mock-automation.json', '/dev/mock-workflows.json'].map(fetchJson))
    .then(([desk, session, agents, addons, m3, m4]) => {
      Object.assign(desk, { routines: m3.routines, standing_queues: m3.standing_queues });
      Object.assign(desk, { workflows: m4.workflows, workflow_runs: m4.workflow_runs, approvals: m4.approvals, watches: m4.watches });
      desk.needs_you.push(...m3.needs_you, ...m4.needs_you);
      mock.receipts = new Map();
      mock.archivedWorkflows = [];
      mock.desk = desk;
      mock.session = session;
      mock.knowledge = desk._mock?.knowledge || [];
      mock.previews = agents.previews || {};
      mock.available = addons.available || [];
    });
  return mock.loading;
}

export async function mockApi(method, path, body) {
  await loadMock();
  await new Promise((r) => setTimeout(r, 60));
  const url = new URL(path, location.origin);
  const p = url.pathname.replace(/^\/api\/missions(?=\/|$)/, '/api/tasks');
  if (method === 'GET' && p === '/api/assistant/history') return {history: mock.desk.assistant?.history || [], next: null};
  if (method === 'POST' && body?.undo && p.endsWith('/message')) throw new ApiError(400,'MOCK_ONLY','Mock mode cannot deliver messages. Your text was not sent.');
  if (method === 'GET' && p === '/api/conversations') return {conversations: structuredClone((mock.desk.sessions || []).filter((s) => inProject(sessionProject(s),url.searchParams.get('workspace') || ''))),next:null};
  if (method === 'GET' && p === '/api/workflow-runs' && url.searchParams.has('project_id')) {
    const project = mock.desk.workspaces.find((w) => String(w.id) === url.searchParams.get('project_id'));
    const workflow_runs = project ? (mock.desk.workflow_runs || []).filter((r) =>
      r.workspace_id != null ? String(r.workspace_id) === String(project.id) : wsPath(r.workspace) === project.path)
      .map((r) => ({ ...r, workspace_id: project.id })) : [];
    return { workflow_runs: structuredClone(workflow_runs) };
  }
  if (/^\/api\/(workflows|workflow-runs|approvals|watches)(\/|$)/.test(p)) return mockM4(method, p, body);
  if (method === 'POST' && p === '/api/projects') {
    const project = mock.desk.workspaces.find((w) => w.path === body.path);
    if (!project) throw new ApiError(404, 'NOT_FOUND', 'No mock project');
    Object.assign(project, body);
    return structuredClone({ project });
  }
  const automation = p.match(/^\/api\/routines(?:\/([^/]+))?(\/action)?$/);
  if (automation) return mockRoutine(method, automation[1], !!automation[2], body);
  const queue = p.match(/^\/api\/agents\/([^/]+)\/queues\/(\d+)\/action$/);
  if (queue) {
    const lane = mock.desk.standing_queues.find((l) => l.agent_id === safeDecode(queue[1]) && l.project_id === Number(queue[2]));
    if (!lane) throw new ApiError(404, 'NOT_FOUND', 'No mock queue');
    if (lane.revision !== body.revision) throw new ApiError(409, 'REVISION_CHANGED', 'Mock queue changed. Review it before trying again.');
    if (body.action === 'fresh_next' && lane.current_mission) throw new ApiError(409, 'QUEUE_BUSY', 'Mock queue still has unsettled work.');
    lane.revision++;
    if (body.action === 'fresh_next') { lane.session_id = null; lane.session = null; }
    else lane.paused = body.action === 'pause';
    return structuredClone({ lane });
  }
  const agentEdit = p.match(/^\/api\/agents\/([^/]+)$/);
  if (method === 'POST' && agentEdit) {
    const agent = (mock.desk.agents || []).find((a) => a.id === safeDecode(agentEdit[1]));
    if (!agent) throw new ApiError(404, 'NOT_FOUND', 'No mock agent');
    if (agent.builtin && body.mode && body.mode !== agent.mode) throw new ApiError(400, 'BAD_REQUEST', 'The assistant mode is protected');
    Object.assign(agent, body, { updated_at: new Date().toISOString() });
    return structuredClone({ agent });
  }
  if (method === 'GET') {
    if (p === '/api/desk') return structuredClone(mock.desk);
    if (p === '/api/settings') return structuredClone(mock.desk.settings || {});
    if (p === '/api/knowledge') {
      const q = (url.searchParams.get('q') || '').toLowerCase().trim();
      const workspace = url.searchParams.get('workspace');
      const words = q.split(/\s+/).filter(Boolean);
      const items = mock.knowledge.filter((k) => {
        const hay = `${k.title} ${k.body} ${[].concat(k.tags || []).join(' ')} ${k.kind}`.toLowerCase();
        return (!workspace || !k.workspace || normPath(wsPath(k.workspace)) === normPath(workspace)) && words.every((w) => hay.includes(w));
      });
      return { items: structuredClone(items) };
    }
    if (p === '/api/projects') return { projects: structuredClone((mock.desk.workspaces || []).filter((w) => !w.managed || url.searchParams.get('managed') === '1')) };
    if (p === '/api/agents') {
      const all = ['1', 'true'].includes(url.searchParams.get('archived'));
      return { agents: structuredClone((mock.desk.agents || []).filter((a) => all || !a.archived)) };
    }
    if (p === '/api/addons') return structuredClone({ addons: mock.desk.addons || [], available: mock.available });
    if (p === '/api/assistant') {
      const a = mock.desk.assistant || {};
      return structuredClone({
        agent: (mock.desk.agents || []).find((x) => x.id === a.agent_id) || null,
        session: (mock.desk.sessions || []).find((x) => x.id === a.session_id) || null,
      });
    }
    let m = p.match(/^\/api\/agents\/([^/]+)$/);
    if (m) return mockAgent(safeDecode(m[1]));
    m = p.match(/^\/api\/projects\/([^/]+)$/);
    if (m) {
      const project = (mock.desk.workspaces || []).find((w) => String(w.id) === safeDecode(m[1]));
      if (!project) throw new ApiError(404, 'NOT_FOUND', 'No such project');
      return structuredClone({
        project,
        missions: (mock.desk.tasks || []).filter((t) => inProject(t.workspace, project.path)),
        channel: (mock.desk.board || []).filter((mail) => !mail.workspace || inProject(mail.workspace, project.path)),
        memory: mock.knowledge.filter((k) => !k.workspace || inProject(k.workspace, project.path)),
        routines: mock.desk.routines.filter((r) => inProject(r.workspace, project.path)),
        standing_queues: mock.desk.standing_queues.filter((l) => l.project_id === project.id),
        messages: [],
      });
    }
    m = p.match(/^\/api\/tasks\/([^/]+)$/);
    if (m) {
      const task = (mock.desk.tasks || []).find((t) => String(t.id) === safeDecode(m[1]));
      if (!task) throw new ApiError(404, 'NOT_FOUND', 'No such mission');
      return structuredClone({ task, subtasks: (mock.desk.tasks || []).filter((t) => String(t.parent_id) === String(task.id)), messages: [] });
    }
    m = p.match(/^\/api\/sessions\/([^/]+)$/);
    if (m) return mockSession(safeDecode(m[1]));
    m = p.match(/^\/api\/sessions\/([^/]+)\/events$/);
    if (m) return { events: [] };
  }
  toast(`Mock mode: ${method} ${url.pathname}`, 'info', body === undefined ? '' : JSON.stringify(body));
  return { ok: true, mock: true };
}

// GET /api/agents/:id, put together from the mock desk plus the previews in mock-agents.json.
export function mockAgent(id) {
  const d = mock.desk;
  const agent = (d.agents || []).find((a) => a.id === id);
  if (!agent) throw new ApiError(404, 'NOT_FOUND', `No agent ${id}`);
  return structuredClone({
    agent,
    addons: (d.addons || []).filter((x) => (agent.addons || []).includes(x.id)),
    preview: mock.previews[id] || { skills: [], agents: [], mcp_servers: ['krino'], policies: [], flags: [] },
    missions: (d.tasks || []).filter((t) => t.agent_id === id),
    sessions: (d.sessions || []).filter((s) => s.agent_id === id),
    routines: d.routines.filter((r) => r.agent_id === id),
    standing_queues: d.standing_queues.filter((l) => l.agent_id === id),
  });
}

export function mockRoutine(method, id, action, body) {
  const list = mock.desk.routines;
  const r = list.find((x) => String(x.id) === id);
  const key = `${id}:${body?.request_id}`;
  if (action && body.action === 'run_now' && mock.receipts.has(key)) {
    const receipt = mock.receipts.get(key);
    if (receipt.revision !== body.revision) throw new ApiError(409, 'REVISION_CHANGED', 'Use the original revision for this request.');
    return structuredClone(receipt.response);
  }
  if (method === 'GET') return structuredClone(id ? { routine: r, runs: r?.last_run ? [r.last_run] : [] } : { routines: list.filter((x) => !x.archived) });
  if (!id) {
    const project = (mock.desk.workspaces || []).find((w) => normPath(w.path) === normPath(body.workspace));
    const routine = { ...body, id: Math.max(0, ...list.map((x) => x.id)) + 1, revision: 1, agent_id: body.agent, workspace_id: project?.id };
    list.push(routine);
    return structuredClone({ routine });
  }
  if (!r) throw new ApiError(404, 'NOT_FOUND', 'No mock routine');
  if (body.revision !== r.revision) throw new ApiError(409, 'REVISION_CHANGED', 'Mock routine changed. Review the current revision; your draft is preserved.');
  if (r.archived) throw new ApiError(400, 'BAD_REQUEST', 'Mock routine is archived');
  if (action && body.action === 'run_now') {
    const run = { id: mock.receipts.size + 1, task_id: 900 + r.id, status: 'open', result: null };
    r.last_run = run;
    const response = structuredClone({ routine: r, run });
    mock.receipts.set(key, { revision: body.revision, response });
    if (r.name.includes('Lost response')) throw new ApiError(0, 'unreachable', 'Mock response lost after commit. Retry Run now to recover the original request.');
    return response;
  }
  if (action && body.action === 'fresh_next' && r.current_task_id) throw new ApiError(409, 'ROUTINE_BUSY', 'Mock routine still has current work.');
  if (method === 'DELETE') { r.archived = true; r.enabled = false; }
  else if (action) {
    if (body.action === 'fresh_next') r.session_id = null;
    else { r.enabled = body.action === 'resume'; r.paused_reason = null; }
  } else Object.assign(r, body);
  r.revision++;
  return structuredClone({ routine: r });
}

export function mockSession(id) {
  const base = structuredClone(mock.session);
  if (base.session?.id === id) return base;
  const s = (mock.desk.sessions || []).find((x) => x.id === id);
  if (!s) throw new ApiError(404, 'not_found', `No session ${id}`);
  const own = base._mock?.sessions?.[id];
  return {
    session: s,
    runs: own?.runs || base._mock?.generic_runs || [],
    events: own?.events || base._mock?.generic_events || [],
    questions: [],
    output: [],
    children: (mock.desk.sessions || []).filter((c) => c.parent_id === id),
  };
}

// ---------- toasts and actions ----------

export function toast(message, kind = 'info', detail = '') {
  const box = $('#toasts');
  let gone = false;
  const dismiss = () => {
    if (gone) return;
    gone = true;
    el.classList.add('out');
    setTimeout(() => el.remove(), 260);
  };
  const el = h('div', { class: `toast toast-${kind}`, role: kind === 'error' ? 'alert' : null },
    icon(kind === 'error' ? 'alert' : kind === 'ok' ? 'check' : 'info'),
    h('div', { class: 'toast-msg' }, message),
    detail ? h('div', { class: 'toast-detail' }, truncate(detail, 300)) : null,
    h('button', { type: 'button', class: 'icon-btn', 'aria-label': 'Dismiss', onclick: dismiss }, icon('x')));
  box.appendChild(el);
  while (box.querySelectorAll(':scope > .toast').length > 4) box.querySelector(':scope > .toast').remove();
  setTimeout(dismiss, kind === 'error' ? 8000 : 4200);
}

// Runs an operator action: disables the button, reports errors as toasts and refreshes the desk.
// `onError` sees the API error after its toast, for example to close a form that went stale.
export async function act(btn, fn, okMessage, onError) {
  const connection = auth.generation;
  if (btn) {
    if (btn.disabled) return undefined;
    btn.disabled = true;
    btn.classList.add('busy');
    btn.setAttribute('aria-busy', 'true');
  }
  try {
    const res = (await fn()) ?? {};
    if (connection !== auth.generation) return undefined;
    if (okMessage && !MOCK) toast(typeof okMessage === 'function' ? okMessage(res) : okMessage, 'ok');
    pollSoon();
    return res;
  } catch (err) {
    if (connection !== auth.generation) return undefined;
    toast(err.message || 'Something went wrong', 'error', err.code && !/^http_/.test(err.code) ? err.code : '');
    onError?.(err);
    return undefined;
  } finally {
    if (btn) {
      btn.disabled = false;
      btn.classList.remove('busy');
      btn.removeAttribute('aria-busy');
    }
  }
}

// Two-step button for destructive actions; the armed state survives re-renders.
export function confirmBtn({ key, cls, label, armedLabel, iconName, title, run }) {
  const text = h('span', null, label);
  const b = h('button', { type: 'button', class: cls, title }, iconName ? icon(iconName) : null, text);
  let timer = 0;
  const setArmed = (on, ms = 3500) => {
    clearTimeout(timer);
    b.classList.toggle('armed', on);
    text.textContent = on ? armedLabel : label;
    if (on) {
      armed.set(key, Date.now() + ms);
      timer = setTimeout(() => setArmed(false), ms);
    } else armed.delete(key);
  };
  const until = armed.get(key);
  if (until && until > Date.now()) setArmed(true, until - Date.now());
  b.addEventListener('click', (e) => {
    e.stopPropagation();
    if (!b.classList.contains('armed')) { setArmed(true); return; }
    setArmed(false);
    const pending = run(b);
    const mine = confirming.get(key) || new Set();
    confirming.set(key, mine);
    Promise.resolve(pending).finally(() => {
      // Every button painted for this action while it was out, the first and any repaint, recovers.
      confirming.delete(key);
      for (const reset of mine) reset();
    });
  });
  // A repaint while the request is out builds a fresh button; it must still read as working, never as an
  // idle "Cancel" that did nothing, and it must come back when the request settles, failed or not.
  if (confirming.has(key)) {
    b.disabled = true; b.classList.add('busy'); b.setAttribute('aria-busy', 'true'); text.textContent = 'Working…';
    confirming.get(key).add(() => {
      b.disabled = false; b.classList.remove('busy'); b.removeAttribute('aria-busy');
      text.textContent = b.classList.contains('armed') ? armedLabel : label;
    });
  }
  return b;
}

const confirming = new Map();

// Cancel a mission and say what really happened: the server answers with the mission it now holds,
// so an accepted request that left the mission running (or answered without one) is an error, not a
// success toast.
export async function cancelMissionRequest(taskId) {
  const slow = setTimeout(() => toast('Still stopping the mission. Waiting for the agent to confirm.', 'info'), 4000);
  try {
    const res = await api('POST', `/api/tasks/${enc(taskId)}/action`, { action: 'cancel' });
    if (MOCK) return res;
    const status = res?.task?.status;
    if (!status) throw new Error('The server did not say whether the mission was cancelled. Check it before trying again.');
    if (status !== 'cancelled') throw new Error(`The cancel was not applied: the mission is still ${status}.`);
    return res;
  } finally { clearTimeout(slow); }
}

// ---------- polling ----------

let pollTimer = 0;
let polling = false;
let pollAgain = false;

export async function poll() {
  clearTimeout(pollTimer);
  if (store.authFailed) return;
  if (polling) { pollAgain = true; return; }
  polling = true;
  const generation = auth.generation;
  try {
    store.deskPollSeq++;
    const desk = await api('GET', '/api/desk');
    if (generation !== auth.generation) return;
    const now = toMs(desk.now);
    if (Number.isFinite(now)) store.skew = now - Date.now();
    store.desk = desk;
    store.status = 'live';
    store.error = '';
    render();
  } catch (err) {
    if (generation === auth.generation && err.status !== 401) {
      store.status = 'offline';
      store.error = err.message;
      renderConn();
      if (!store.desk) renderLoadError(err);
    }
  } finally {
    if (generation === auth.generation) {
      polling = false;
      const wait = pollAgain ? 50 : document.hidden ? POLL_HIDDEN_MS : POLL_MS;
      pollAgain = false;
      pollTimer = setTimeout(poll, wait);
    }
  }
}

export function pollSoon() {
  if (polling) { pollAgain = true; return; }
  clearTimeout(pollTimer);
  pollTimer = setTimeout(poll, 60);
}

document.addEventListener('visibilitychange', () => { if (!document.hidden) pollSoon(); });

setInterval(() => {
  for (const el of $$('time[data-ts]')) {
    const txt = ago(Number(el.dataset.ts));
    if (el.textContent !== txt) el.textContent = txt;
  }
}, 15000);

// ---------- keyed rendering ----------

export function isEditing(el) {
  if (!el || el === document.body) return false;
  if (el.isContentEditable) return true;
  const tag = el.tagName;
  return tag === 'TEXTAREA' || tag === 'SELECT' || (tag === 'INPUT' && !['button', 'submit', 'reset'].includes(el.type));
}

// A section is left alone while the operator types or selects text in it; it catches up on blur.
let deferred = false;
export function busy(container, retainedFocus = null) {
  const a = document.activeElement;
  if (a && a !== retainedFocus && container.contains(a) && isEditing(a)) { deferred = true; return true; }
  const sel = document.getSelection();
  if (sel && !sel.isCollapsed && sel.rangeCount && container.contains(sel.anchorNode)) { deferred = true; return true; }
  return false;
}
document.addEventListener('focusout', () => {
  if (!deferred) return;
  setTimeout(() => { if (deferred) { deferred = false; render(); } }, 150);
});

// items: [{ key, sig, render }] — unchanged items keep their DOM (inputs, open details, scroll).
export function reconcile(container, items, retainedFocus = null) {
  if (busy(container, retainedFocus)) return false;
  const existing = new Map();
  for (const el of Array.from(container.children)) {
    if (el.dataset.key) existing.set(el.dataset.key, el); else el.remove();
  }
  const used = new Set();
  let prev = null;
  for (const item of items) {
    let el = existing.get(item.key);
    if (!el || el.dataset.sig !== item.sig) {
      const fresh = item.render();
      fresh.dataset.key = item.key;
      fresh.dataset.sig = item.sig;
      if (el) el.replaceWith(fresh);
      el = fresh;
    }
    used.add(el);
    const want = prev ? prev.nextElementSibling : container.firstElementChild;
    if (want !== el) container.insertBefore(el, want);
    prev = el;
  }
  for (const el of Array.from(container.children)) if (!used.has(el)) el.remove();
  return true;
}

export function markStale(container) {
  for (const el of Array.from(container.children)) el.dataset.sig = 'stale';
}

export function setSig(el, sig) {
  if (el.dataset.sig === sig) return false;
  el.dataset.sig = sig;
  return true;
}

// Cards can exist in both views (home and session); focus the copy that is on screen.
export function focusVisible(selector) {
  requestAnimationFrame(() => $$(selector).find((el) => el.offsetParent !== null)?.focus());
}

export function emptyEl(iconName, title, sub, action) {
  return h('div', { class: 'empty' }, icon(iconName), h('div', null, h('strong', null, title), sub ? [' ', sub] : null), action || null);
}

export function loadingEl(text = 'Loading…') {
  return h('div', { class: 'loading' }, h('span', { class: 'spinner', 'aria-hidden': 'true' }), text);
}

// ---------- lookups ----------

export const desk = () => store.desk || {};
export const sessionById = (id) => (id == null ? null : (desk().sessions || []).find((s) => s.id === id)
  || (sv.detail?.children || []).find((s) => s.id === id) || (sv.detail?.session?.id === id ? sv.detail.session : null));
export const taskById = (id) => (id == null ? null : (desk().tasks || []).find((t) => String(t.id) === String(id)) || ui.taskCache.get(String(id)) || null);
export const taskCode = (id) => taskById(id)?.code || `T-${id}`;
export const scheduleById = (id) => (desk().schedules || []).find((s) => s.id === id) || null;

// Agents and add-ons (0.2). The assistant is a built-in agent with one standing conversation.
// The personal names and accent live in the desk settings; every value is data, so views set them as text.
export function names() {
  const s = desk().settings || {};
  const pick = (v, fallback) => (typeof v === 'string' && v.trim() ? v.trim() : fallback);
  return {
    product: pick(s.product_name, 'Krino'),
    home: pick(s.home_name, 'Home'),
    assistant: pick(s.assistant_name, 'Assistant'),
    operator: pick(s.operator, 'the operator'),
  };
}

const ACCENTS = new Set(['#5b5bd6', '#7c3aed', '#2563eb', '#0ea5e9', '#0f9d8a', '#16a34a', '#d97706', '#ef5b2f', '#e11d48']);

function luminance(hex) {
  const lin = (i) => { const c = parseInt(hex.slice(i, i + 2), 16) / 255; return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4; };
  return 0.2126 * lin(1) + 0.7152 * lin(3) + 0.0722 * lin(5);
}

const contrastOf = (a, b) => (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);

// Same as CSS color-mix(in srgb, hex pct%, other).
function mixHex(hex, pct, other) {
  const part = (h, i) => parseInt(h.slice(i, i + 2), 16);
  return '#' + [1, 3, 5].map((i) => Math.round((part(hex, i) * pct + part(other, i) * (100 - pct)) / 100).toString(16).padStart(2, '0')).join('');
}

// Button text is white or ink, whichever reads better. Accent text darkens until it reads on white and on the
// accent tint (--soft); the hover shade moves away from the text color so the button keeps its contrast.
export function applyAccent(hex) {
  const configured = String(hex).toLowerCase();
  const accent = ACCENTS.has(configured) ? configured : '#5b5bd6';
  const lum = luminance(accent);
  const root = document.documentElement.style;
  const whiteText = contrastOf(lum, 1) >= contrastOf(lum, luminance('#101217'));
  const hover = mixHex(accent, 88, whiteText ? '#000000' : '#ffffff');
  const soft = luminance(mixHex(accent, 11, '#ffffff'));
  let pct = contrastOf(lum, 1) < 4.5 ? 66 : 100;
  while (pct > 0 && contrastOf(luminance(mixHex(accent, pct, '#000000')), soft) < 4.5) pct -= 2;
  root.setProperty('--accent', accent);
  root.setProperty('--accent-fg', whiteText ? '#fff' : '#101217');
  root.setProperty('--accent-hover', hover);
  root.setProperty('--accent-text', pct === 100 ? accent : `color-mix(in srgb, ${accent} ${pct}%, #000)`);
  root.setProperty('--desk-accent', accent === '#5b5bd6' ? '#5648d8' : accent);
  root.setProperty('--desk-accent-hover', accent === '#5b5bd6' ? '#4334c5' : hover);
  root.setProperty('--rail-cta', accent === '#5b5bd6' ? '#6859ea' : accent);
}

// Technical details stay folded unless the operator asked to see them by default.
export function technicalDetails(summary, nodes, key) {
  const open = String(ls.get(K.technicalOpen, '')) === '1';
  if (key) {
    const fold = details(key,open,'technical',summary,nodes);
    fold.dataset.technical = '';
    return fold;
  }
  return h('details', { class: 'technical', 'data-technical': '', open }, h('summary', null, summary), nodes);
}

export const assistantName = () => names().assistant;

// Plain-words tags for the card kinds; a kind this build doesn't know gets a generic tag, never its raw key.
const NEED_TAG = {
  questions: 'Questions',
  settled: 'Ready to implement',
  approval: 'Access',
  attention: 'Attention',
  stalled: 'Problem',
  blocked_mission: 'Blocked mission',
  human_task: 'Your task', // copy-lint: technical
  review: 'Result',
  workflow_gate: 'Gate',
  intent_verification: 'Verify external effect',
  routine_paused: 'Paused routine',
  tracker_failed: 'GitHub update',
  message_budget: 'Wake limit',
  watch_budget: 'Check-in limit',
};
export const needTag = (kind) => NEED_TAG[kind] || 'Needs your attention';

// ---------- runtimes (first-class CLIs & remote servers) ----------

export const DEFAULT_RUNTIMES = [
  { id: 'copilot', name: 'GitHub Copilot', driver: 'copilot', builtin: true, models: [], tiers: {}, config: {}, status: {}, capabilities: { transport: 'copilot-jsonl', live_steering: false, autonomous_cli: false, remote_capable: false, supports_mcp: true, supports_skills: true, supports_terminal: true, discovers_models: false } },
  { id: 'agency', name: 'Agency', driver: 'agency', builtin: true, models: [], tiers: {}, config: {}, status: {}, capabilities: { transport: 'copilot-jsonl', live_steering: false, autonomous_cli: false, remote_capable: false, supports_mcp: true, supports_skills: true, supports_terminal: true, discovers_models: false } },
  { id: 'opencode-acp', name: 'OpenCode (Local ACP)', driver: 'opencode-acp', builtin: true, models: [], tiers: {}, config: {}, status: {}, capabilities: { transport: 'acp-stdio', live_steering: true, autonomous_cli: true, remote_capable: false, supports_mcp: true, supports_skills: true, supports_terminal: false, discovers_models: false } },
];

export const DRIVER_LABEL = {
  copilot: 'GitHub Copilot CLI',
  agency: 'Agency CLI',
  'opencode-acp': 'OpenCode (Local ACP)',
  'opencode-server': 'OpenCode Server (dispatch-only)',
  relay: 'Krino Relay',
  'custom-acp': 'Custom ACP CLI',
};

export const runtimeList = () => {
  const list = desk().runtimes;
  return Array.isArray(list) && list.length ? list : DEFAULT_RUNTIMES;
};
export const runtimeById = (id) => {
  if (!id) return null;
  return runtimeList().find((r) => r.id === id) || null;
};
export const runtimeDriverSpecs = () => (Array.isArray(desk().runtime_drivers) ? desk().runtime_drivers : []);
export const runtimeModels = (id) => {
  const rt = runtimeById(id);
  return Array.isArray(rt?.models) ? rt.models : [];
};
export const DEFAULT_TIERS = ['fast', 'workhorse', 'frontier'];
export const tierList = () => {
  const list = desk().settings?.tier_names;
  return Array.isArray(list) && list.length ? list : DEFAULT_TIERS;
};
export const TIERS = DEFAULT_TIERS;
const tierLabel = (t) => (t ? t[0].toUpperCase() + t.slice(1) : '');

export const runtimeTiers = (id) => {
  const global = desk().settings?.model_tiers || {};
  const rt = runtimeById(id);
  const per = rt?.tiers || desk().settings?.runtime_tiers?.[id] || {};
  const merged = {};
  for (const t of tierList()) {
    const v = per?.[t]?.trim() || global?.[t]?.trim() || '';
    if (v) merged[t] = v;
  }
  return merged;
};
export const runtimeCaps = (id) => runtimeById(id)?.capabilities || {};
// An agent's raw tool name ("read", "bash") is not progress a manager can use. A bare tool name becomes plain
// wording; anything else is already a sentence and stays as it is. The raw name remains in tooltips.
const TOOL_PROGRESS = [
  [/^(read|view|cat|open|notebookread)$/i, 'Reading files'],
  [/^(write|edit|multiedit|patch|apply_patch|notebookedit|create)$/i, 'Editing files'],
  [/^(bash|shell|exec|run|powershell|terminal)$/i, 'Running a command'],
  [/^(grep|glob|search|find|ls|list)$/i, 'Searching the project'],
  [/^(web\w*|fetch)$/i, 'Looking something up online'],
  [/^(task|agent)$/i, 'Handing a step to a helper'],
  [/^todo\w*$/i, 'Planning the next steps'],
];
export const plainProgress = (text) => {
  const raw = String(text ?? '').trim().replace(/[.…]+$/, '');
  if (!/^[A-Za-z_][\w-]*$/.test(raw)) return text;
  const hit = TOOL_PROGRESS.find(([re]) => re.test(raw));
  return hit ? hit[1] : text;
};

export const toolLabel = (id) => {
  if (!id) return 'CLI';
  const rt = runtimeById(id);
  if (rt?.name) return rt.name;
  return TOOL_LABEL[id] || cap(id);
};

// ---------- model choice (shared by New mission, the step editor and the agent profile) ----------

// Mirrors the server: a choice, else the agent's model, else the default model. The server stays authoritative.
export function resolveModelSpec(spec, agentModel = '', defaultModel = '', tiers = {}) {
  const raw = String(spec || '').trim() || String(agentModel || '').trim() || String(defaultModel || '').trim();
  if (!raw) return { ok: true, text: 'the CLI’s own default model' };
  if (!raw.startsWith('tier:')) return { ok: true, model: raw, text: raw };
  const name = raw.slice(5);
  const allowed = tierList();
  if (!allowed.includes(name)) return { ok: false, text: `Unknown model tier "${name}". Available tiers: ${allowed.join(', ')}.` };
  const model = tiers?.[name]?.trim();
  if (!model) return { ok: false, text: `${tierLabel(name)} isn't set up. Set it in Settings → Models, or pick another model.` };
  return { ok: true, model, text: `${tierLabel(name)} → ${model}` };
}

const CUSTOM = '__custom';

export function modelPicker({ value = '', agentModel = '', runtimeId = '', tiers = null, defaultModel = null, defaultLabel = 'Agent default' } = {}) {
  const st = { value: String(value || ''), agentModel, runtimeId: String(runtimeId || ''), tiers, defaultModel, custom: false };
  const settings = () => desk().settings || {};
  const effectiveRuntime = () => st.runtimeId || settings().default_tool || 'copilot';
  const tierMap = () => st.tiers || runtimeTiers(effectiveRuntime());
  const availableModels = () => runtimeModels(effectiveRuntime());
  const fallback = () => (st.defaultModel == null ? settings().default_model || '' : st.defaultModel);
  const select = h('select', { 'aria-label': 'Model' });
  const input = h('input', { 'aria-label': 'Model ID', placeholder: 'For example opencode/big-pickle or gpt-5', autocomplete: 'off', hidden: true });
  const status = h('p', { class: 'hint model-status', role: 'status' });
  const root = h('div', { class: 'model-picker' }, select, input, status);
  const incomplete = () => st.custom && !st.value.trim();
  const resolution = () => (incomplete() ? { ok: false, text: 'Enter a model ID, or pick another choice.' } : resolveModelSpec(st.value, st.agentModel, fallback(), tierMap()));
  const sync = () => {
    const models = availableModels();
    const modelIds = new Set(models.map((m) => m.id));
    const tiersNow = tierList();
    const known = st.value === '' || tiersNow.some((t) => st.value === `tier:${t}`) || modelIds.has(st.value);
    const isCustom = (!known && !st.value.startsWith('tier:')) || st.custom;
    const rtName = toolLabel(effectiveRuntime());
    const tierOpts = tiersNow.map((t) => [`tier:${t}`, `${tierLabel(t)} → ${tierMap()[t]?.trim() || 'not set up'}`]);
    const modelOpts = models.map((m) => [m.id, `${m.name || m.id}${m.free ? ' (free)' : ''} · ${m.id}`]);
    const sig = sigOf(defaultLabel, tierOpts, modelOpts, st.value.startsWith('tier:') && !known ? st.value : '');
    if (setSig(select, sig)) {
      const nodes = [h('option', { value: '' }, defaultLabel)];
      nodes.push(h('optgroup', { label: 'Model tiers' }, tierOpts.map(([v, text]) => h('option', { value: v }, text))));
      if (modelOpts.length) {
        nodes.push(h('optgroup', { label: `Models on ${rtName} (${modelOpts.length})` }, modelOpts.map(([v, text]) => h('option', { value: v }, text))));
      }
      nodes.push(h('option', { value: CUSTOM }, 'A specific model ID…'));
      if (!known && st.value.startsWith('tier:')) nodes.push(h('option', { value: st.value }, `Unknown tier “${st.value.slice(5)}”`));
      select.replaceChildren(...nodes);
    }
    select.value = isCustom ? CUSTOM : st.value;
    input.hidden = !isCustom;
    input.setAttribute('aria-invalid', incomplete() ? 'true' : 'false');
    if (isCustom && input.value.trim() !== st.value) input.value = st.value;
    const r = resolution();
    status.textContent = r.ok ? `Uses ${r.text}.` : r.text;
    status.classList.toggle('bad', !r.ok);
    root.dataset.ok = r.ok ? '1' : '0';
  };
  // 'input' reaches the form's own listeners after this one, so the choice must already be taken by then.
  const choose = () => {
    st.custom = select.value === CUSTOM;
    st.value = st.custom ? input.value.trim() : select.value;
    sync();
    if (st.custom) input.focus();
  };
  select.addEventListener('input', choose);
  select.addEventListener('change', choose);
  input.addEventListener('input', () => { st.value = input.value.trim(); sync(); });
  Object.defineProperties(root, {
    value: { get: () => st.value, set(v) { st.value = String(v || ''); st.custom = false; sync(); } },
    resolution: { get: resolution },
    ok: { get: () => resolution().ok },
    // An explicit "specific model" choice with no ID: draft-invalid, unlike an unmapped tier, which still saves.
    incomplete: { get: incomplete },
  });
  root.refresh = (next = {}) => { Object.assign(st, next); sync(); };
  sync();
  return root;
}

export const agentList = () => (Array.isArray(desk().agents) ? desk().agents : []);
export const agentById = (id) => (id == null || id === '' ? null : agentList().find((a) => a.id === id) || null);
export const addonList = () => (Array.isArray(desk().addons) ? desk().addons : adState.addons || []);
export const addonById = (id) => addonList().find((x) => x.id === id) || null;
// Agents you can give missions to: the assistant works only in its own conversation.
export const missionAgents = () => agentList().filter((a) => !a.archived && !a.builtin);
export const isDefaultAgent = (a) => !!a && !a.builtin && a.id === desk().settings?.default_agent;
export const assistantSessionId = () => desk().assistant?.session_id || null;
export const isAssistantSession = (id) => id != null && id === assistantSessionId();
export const sessionTitle = (s) => (s && isAssistantSession(s.id) ? assistantName() : s?.name || '');
export const sessionName = (id) => sessionTitle(sessionById(id));
export const sessionProject = (s) => s?.project || s?.workspace;
export const agentLabel = (x) => x?.agent_name || agentById(x?.agent_id)?.name || '';
// Projects you work in; the assistant's own folder is its private home, not a project for missions.
// Every project folder the UI can resolve by id or path, Krino-managed private ones included.
export const allProjects = () => {
  const home = normPath(agentById(desk().assistant?.agent_id)?.project || '');
  return (desk().workspaces || []).filter((w) => !home || normPath(w.path) !== home);
};
// Projects a person can pick: folder projects and logical (folderless) ones, each by its project name.
// A logical project's private folder is never shown as a path; see projects.js for the seam over identities.
export const projectList = () => allProjects();
// The Inbox route for a project folder. The project id rides in the route, so a reload or deep link keeps the scope.
export const inboxHref = (path) => {
  const project = allProjects().find((w) => normPath(w.path) === normPath(path));
  return project ? `#/inbox?project=${enc(project.id)}` : '#/inbox';
};
// Home's project filter: the chosen project's folder, or '' for all projects.
export const activeProject = () => (ui.project && projectList().some((w) => normPath(w.path) === normPath(ui.project)) ? ui.project : '');
// A folder belongs to a project when it is the project, is inside it, or is one of its git worktrees.
export function inProject(folder, project) {
  if (!project) return true;
  const a = normPath(wsPath(folder));
  const b = normPath(project);
  return !!a && (a === b || a.startsWith(`${b}/`) || a.startsWith(`${b}.worktrees/`));
}
export const count = (v) => (Array.isArray(v) ? v.length : Number(v) || 0);
export const byName = (a, b) => String(a.name || a.id || '').localeCompare(String(b.name || b.id || ''), undefined, { sensitivity: 'base' });

export function wsName(ws) {
  if (!ws) return '';
  if (typeof ws === 'object') return ws.name || basename(ws.path);
  const hit = (desk().workspaces || []).find((w) => normPath(w.path) === normPath(ws) || w.name === ws);
  return hit?.name || basename(ws);
}
export const wsPath = (ws) => (ws && typeof ws === 'object' ? ws.path || '' : ws || '');

export function agentChip(id, name, link = true) {
  const label = name || agentById(id)?.name || '';
  if (!label) return null;
  const kids = [icon('bot', 'ico-xs'), h('span', { class: 'chip-text' }, label)];
  return link && id
    ? h('a', { class: 'chip chip-agent', href: `#/agents/${enc(id)}`, title: `Agent: ${label}` }, kids)
    : h('span', { class: 'chip chip-agent', title: `Agent: ${label}` }, kids);
}

export const TOOL_LABEL = {
  copilot: 'Copilot',
  agency: 'Agency',
  'opencode-acp': 'OpenCode (ACP)',
  'opencode-server': 'OpenCode Server (dispatch-only)',
  relay: 'Krino Relay',
  other: 'Other',
};
export const PERM_LABEL = { guarded: 'Guarded', autopilot: 'Autopilot', 'read-only': 'Read-only', 'guarded+publish': 'Guarded + publish' };
export const permLabel = (p) => PERM_LABEL[p] || String(p || '').replace(/\+/g, ' + ');
export const WAITING_TEXT = {
  questions: 'Has questions for you',
  settled: 'Ready to implement',
  attention: 'Asked for your attention',
  ended: 'Ended before finishing its mission',
  failed: 'Last run failed',
  interrupted: 'Interrupted by a restart',
  blocked: 'Reported its mission blocked',
  reply: 'Waiting for a teammate’s reply',
  message_budget: 'Automatic message wake limit reached',
};
// How answers and messages reach the agent (the API's "delivery").
export const DELIVERY_TEXT = {
  start: 'Sent. The agent starts on it now.',
  resume: 'Sent. The agent resumes with it now.',
  next_tool_result: 'Sent. The agent picks it up with its next tool call.',
  read_answers: 'Sent. The agent reads it when it checks its answers.',
};
export const deliveryText = (r, fallback) => DELIVERY_TEXT[r && r.delivery] || fallback;

// Mission conversations are named "T-3 Title"; the code is shown as a chip instead.
export function splitName(s, task) {
  const name = sessionTitle(s) || 'Untitled conversation';
  const code = task?.code;
  if (code && name.startsWith(`${code} `)) return { code, name: name.slice(code.length + 1) };
  return { code: code || null, name };
}

export function stateBadge(s) {
  if (s.draining || s.quarantine_reason) return h('span', { class: 'badge badge-needs', title: activityText(s) }, 'Stopping');
  if (s.waiting === 'reply' && !['running', 'stopped'].includes(s.state)) {
    return h('span', { class: 'badge badge-info', title: WAITING_TEXT.reply }, 'Waiting for reply');
  }
  const map = {
    running: ['badge-running', 'Running'],
    idle: ['', 'Idle'],
    needs_you: ['badge-needs', 'Needs you'],
    stopped: ['badge-stopped', 'Stopped'],
  };
  const [cls, label] = map[s.state] || ['', cap(s.state || 'unknown')];
  return h('span', { class: `badge ${cls}`, title: s.state === 'needs_you' ? WAITING_TEXT[s.waiting] || null : null }, label);
}

export function messageBudgetMission(scope) {
  return /^mission:(\d+)$/.exec(String(scope || ''))?.[1] || null;
}
