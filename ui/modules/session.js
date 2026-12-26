import { $, K, MOCK, TOOL_LABEL, act, add, agentChip, agentLabel, api, assistantName, assistantSessionId, auth, basename, busy, cap, clock, clockEl, count, deliveryText, DELIVERY_TEXT, desk, details, duration, emptyEl, enc, expandable, getDraft, h, hostOf, icon, isAssistantSession, isLong, loadingEl, ls, md, mock, names, normPath, permLabel, plural, poll, pollSoon, route, runtimeTiers, safeUrl, scheduleById, serverNow, sessionById, sessionName, sessionProject, sessionTitle, setDraft, setSig, sigOf, splitName, stateBadge, store, taskById, timeEl, toMs, toast, toolLabel, truncate, ui, wsName, wsPath } from './core.js';
import { cancelMissionBtn, clearAttentionBtn, needKind, normQuestion, renderNeedsInto, stopBtn, terminalBtn } from './inbox.js';
import { composeText, hasPendingSend, sendWithUndo, syncSessionComposer } from './composer.js';
import { updateTitle } from './shell.js';
import { reopenControl, WORK_COLS, boardStatus, earlierLinks, missionReport, progressLinks, WF_STATE, activityText, agentCard, currentStep, openTask, renderMailFeed, shownWorkflow, workflowCard, workflows } from './work.js';
import { promoteControl, refreshPromoteSlots } from './promote.js';
import { disclosure, statusPill } from './components.js';
import { COPY } from './copy.js';
import { isAccepted, statusKindFor, taskItem } from './overview.js';
import { retryNote, retryWriteback } from './item.js';

// ---------- session view ----------

export const sv = { id: null, assistant: false, detail: null, tl: null, es: null, loading: false, lastDetail: 0, lastUpdated: '', notFound: false, mockTimer: 0, retryTimer: 0, fallbackTimer: 0, stallTimer: 0, streamGen: 0, title: '' };

export const RUN_KIND = { start: 'start', resume: 'resume', answers: 'answers', message: 'message', nudge: 'nudge', children: 'children finished', subtasks: 'sub-missions finished', schedule: 'schedule', interactive: 'interactive' };
export const PROMPT_KIND = {
  start: 'Original request', resume: 'Resume', answers: 'Your answers', message: 'Your message',

  children: 'Child conversations finished', subtasks: 'Sub-missions finished', schedule: 'Scheduled run', interactive: 'Interactive',
  implement: 'Start implementation', implementation: 'Start implementation', follow_up: 'Your follow-up',
};
export const OPERATOR_KINDS = new Set(['message', 'answers', 'follow_up', 'implement', 'implementation']);
const ASSISTANT_STATE = { running: 'working', idle: 'ready', needs_you: 'waiting for you', stopped: 'stopped' };
export const assistantConversation = (id) => {
  const s = sv.detail?.session?.id === id ? sv.detail.session : sessionById(id);
  return isAssistantSession(id) || (!!s?.agent_id && s.agent_id === desk().assistant?.agent_id);
};
const sessionMission = (s) => s.task_id != null ? taskById(s.task_id) :
  (desk().tasks || []).find((t) => t.owner_session === s.id && s.name?.startsWith(`${t.code || `T-${t.id}`} `));

// A nudge is the product's automatic reminder, so it carries the product name.
const promptKindLabel = (kind) => (kind === 'nudge' ? `Nudge from ${names().product}` : PROMPT_KIND[kind]);

export function prettyJson(s) {
  if (typeof s !== 'string') { try { return JSON.stringify(s, null, 2); } catch { return String(s); } }
  try { return JSON.stringify(JSON.parse(s), null, 2); } catch { return s; }
}

export function argsPreview(raw, title) {
  if (!raw) return '';
  let v;
  try { v = JSON.parse(raw); } catch { return truncate(String(raw).replace(/\s+/g, ' '), 140); }
  if (v && typeof v === 'object' && !Array.isArray(v)) {
    for (const k of ['command', 'cmd', 'path', 'file', 'filePath', 'query', 'pattern', 'url', 'name', 'title', 'subject', 'prompt', 'description', 'text', 'task', 'setId']) {
      if (typeof v[k] === 'string' && v[k].trim()) {
        const s = v[k].replace(/\s+/g, ' ').trim();
        return title && title.includes(s) ? '' : truncate(s, 140);
      }
    }
    return Object.keys(v).length ? truncate(JSON.stringify(v), 140) : '';
  }
  return truncate(JSON.stringify(v), 140);
}

export class Timeline {
  constructor(scroll, list, jump) {
    this.scroll = scroll;
    this.list = list;
    this.jump = jump;
    this.seen = new Set();
    this.lastId = 0;
    this.msgs = new Map();
    this.tools = new Map();
    this.runs = new Map();
    this.runKinds = new Map();
    this.rows = 0;
    this.group = null;
    this.turnGroups = new Map();
    this.bulk = false;
    this.dirty = new Set();
    this.lastSaid = '';
    list.replaceChildren(h('div', { class: 'tl-empty' }, loadingEl('Loading timeline…')));
    jump.hidden = true;
    // Stay pinned to the newest event while the operator is at the bottom, including when the panel resizes.
    this.pinned = true;
    this.ownScrollTop = null;
    this.onScroll = () => {
      // Our own scroll-to-bottom must not unpin when the layout shifted before its event arrived.
      if (this.ownScrollTop != null && Math.abs(this.scroller.scrollTop - this.ownScrollTop) < 2) { this.ownScrollTop = null; return; }
      this.ownScrollTop = null;
      this.pinned = this.atBottom();
      if (this.pinned) this.jump.hidden = true;
    };
    scroll.addEventListener('scroll', this.onScroll, { passive: true });
    window.addEventListener('scroll', this.onScroll, { passive: true });
    this.ro = typeof ResizeObserver === 'function' ? new ResizeObserver(() => { if (this.pinned) this.toBottom(false); }) : null;
    this.ro?.observe(scroll);
    this.ro?.observe(list);
    jump.onclick = () => this.toBottom(true);
  }

  destroy() {
    this.scroll.removeEventListener('scroll', this.onScroll);
    window.removeEventListener('scroll', this.onScroll);
    this.ro?.disconnect();
  }

  // The transcript reads as one ordinary page: when its panel does not scroll on its own, the page does.
  get scroller() {
    const el = this.scroll;
    return el.isConnected && getComputedStyle(el).overflowY === 'visible' ? document.scrollingElement || document.documentElement : el;
  }

  atBottom() { const s = this.scroller; return s.scrollHeight - s.scrollTop - s.clientHeight < 56; }

  toBottom(smooth) {
    const s = this.scroller;
    if (smooth) s.scrollTo({ top: s.scrollHeight, behavior: 'smooth' });
    else {
      const before = s.scrollTop;
      s.scrollTop = s.scrollHeight;
      if (s.scrollTop !== before) this.ownScrollTop = s.scrollTop;
    }
    this.pinned = true;
    this.jump.hidden = true;
  }

  setRuns(runs) { for (const r of runs || []) this.runKinds.set(String(r.id), r.kind); }

  ready() {
    if (!this.rows) this.list.replaceChildren(h('div', { class: 'tl-empty' }, 'No activity yet.'));
  }

  addMany(events) {
    const stick = !this.rows || this.pinned || this.atBottom();
    const sorted = (events || []).slice().sort((a, b) => (Number(a.id) || 0) - (Number(b.id) || 0));
    this.bulk = true;
    let added = 0;
    for (const ev of sorted) if (this.apply(ev)) added++;
    this.bulk = false;
    for (const m of this.dirty) this.paintMsg(m);
    this.dirty.clear();
    this.ready();
    if (stick) this.toBottom(false);
    else if (added) this.jump.hidden = false;
  }

  add(ev) {
    const stick = this.pinned || this.atBottom();
    if (!this.apply(ev)) return false;
    if (stick) this.toBottom(false); else this.jump.hidden = false;
    return true;
  }

  append(el) {
    this.group = null;
    // Only an agent message sets the speaker; anything else ends the run of agent text it belonged to.
    this.speaker = null;
    // Identical system lines back to back (same words, same moment) show once with a count; every event stays in the data.
    const prev = this.list.lastElementChild;
    if (this.rows && prev && /^tl-(note|run err|msg prompt sys)\b/.test(el.className) && prev.className === el.className
        && (prev.dataset.line ?? prev.textContent) === el.textContent) {
      prev.dataset.line ??= prev.textContent;
      const n = Number(prev.dataset.repeat || 1) + 1;
      prev.dataset.repeat = String(n);
      // A generated prompt keeps its count in the header row; other rows carry it on the row itself.
      const host = prev.querySelector(':scope > .tl-msg-head') || prev;
      let badge = host.querySelector(':scope > .tl-repeat');
      if (!badge) { badge = h('span', { class: 'tl-repeat', title: COPY.repeatedEvent }); host.appendChild(badge); }
      badge.textContent = `×${n}`;
      return prev;
    }
    return this.place(el);
  }

  place(el) {
    if (!this.rows) this.list.replaceChildren();
    this.rows++;
    this.list.appendChild(el);
    return el;
  }

  // Keep a turn's steps together even when prose appears between two tool calls.
  stepsFor(runId) {
    if (runId && this.turnGroups.has(runId)) return this.turnGroups.get(runId);
    if (!this.group || this.group.runId !== runId) {
      const summary = h('summary', null);
      const el = h('details', { class: 'tl-steps' }, summary, hideToolsControl());
      this.group = { runId, el, summary, count: 0 };
      if (runId) this.turnGroups.set(runId, this.group);
      this.place(el);
    }
    return this.group;
  }

  addStep(group, toolEl) {
    group.count++;
    group.el.appendChild(toolEl);
    this.paintSteps(group);
  }

  // One muted line per turn: "Working · 3 steps" while it runs, "Worked for 12s · 3 steps" once it has finished.
  paintSteps(group) {
    const steps = plural(group.count, 'step');
    const verb = !group.done ? 'Working' : group.ok ? `Worked${group.took ? ` for ${group.took}` : ''}` : 'Stopped';
    group.summary.textContent = `${verb} · ${steps}`;
    group.summary.className = group.done && group.ok ? 'tl-run ok' : '';
  }

  apply(raw) {
    if (!raw || typeof raw !== 'object') return false;
    const ev = raw.data && typeof raw.data === 'object' && !Array.isArray(raw.data) ? { ...raw.data, ...raw } : raw;
    if (!ev.type) return false;
    if (ev.id != null) {
      const k = String(ev.id);
      if (this.seen.has(k)) return false;
      this.seen.add(k);
      const n = Number(ev.id);
      if (Number.isFinite(n) && n > this.lastId) this.lastId = n;
    }
    switch (ev.type) {
      case 'TEXT_MESSAGE_START': this.msg(ev); return true;
      case 'TEXT_MESSAGE_CONTENT':
      case 'TEXT_MESSAGE_CHUNK': {
        const m = this.msg(ev);
        m.text += ev.delta ?? '';
        this.touch(m);
        return true;
      }
      case 'TEXT_MESSAGE_END': {
        const m = this.msgs.get(String(ev.messageId));
        if (m) { m.done = true; this.touch(m); }
        return !!m;
      }
      case 'TOOL_CALL_START':
      case 'TOOL_CALL_ARGS':
      case 'TOOL_CALL_END':
      case 'TOOL_CALL_RESULT':
      case 'TOOL_CALL_CHUNK': this.toolEvent(ev); return true;
      case 'RUN_STARTED': this.runStarted(ev); return true;
      case 'RUN_FINISHED': this.runFinished(ev); return true;
      case 'RUN_ERROR': this.runError(ev); return true;
      case 'STEP_STARTED':
      case 'STEP_FINISHED': return false;
      case 'STATE_SNAPSHOT': this.snapshot(ev); return true;
      case 'CUSTOM':
        if (ev.name === 'krino.prompt') this.prompt(ev); else this.custom(ev);
        return true;
      default:
        this.note('dot', '', [h('b', null, ev.type)], ev.at);
        return true;
    }
  }

  touch(m) { if (this.bulk) this.dirty.add(m); else this.paintMsg(m); }

  msg(ev) {
    const id = String(ev.messageId ?? `m${this.msgs.size}`);
    let m = this.msgs.get(id);
    if (m) return m;
    const role = ev.role || 'assistant';
    const body = h('div');
    const operator = role === 'user' || role === 'operator';
    const agent = assistantConversation(sv.id) ? assistantName() : agentLabel(sv.detail?.session || sessionById(sv.id)) || 'Agent';
    // Your words are a bubble with no header. Agent text is plain; its speaker shows only when the speaker changes.
    const grouped = !operator && this.speaker === agent;
    const head = operator ? null : grouped ? null : h('div', { class: 'tl-msg-head' }, h('span', { class: 'who' }, agent), clockEl(ev.at));
    const promote = ev.type === 'TEXT_MESSAGE_START' ? promoteControl(sv.id, ev.id, () => this.msgs.get(id)?.text || '') : null;
    const el = h('div', { class: operator ? 'tl-msg prompt' : 'tl-msg assistant streaming' }, head, body, promote);
    m = { id, el, body, text: '', done: false };
    this.msgs.set(id, m);
    this.append(el);
    this.speaker = operator ? null : agent;
    return m;
  }

  paintMsg(m) {
    m.el.classList.toggle('streaming', !m.done);
    if (m.done) m.body.replaceChildren(expandable(md(m.text), `msg:${m.id}`, isLong(m.text, 40, 4000)));
    else m.body.replaceChildren(h('div', { class: 'md' }, h('p', null, m.text)));
  }

  toolEvent(ev) {
    const id = String(ev.toolCallId ?? `t${this.tools.size}`);
    let t = this.tools.get(id);
    if (!t) {
      const st = h('span', { class: 'st', 'aria-hidden': 'true' });
      const nameEl = h('span', { class: 'tname' });
      const titleEl = h('span', { class: 'ttitle' });
      const argsEl = h('span', { class: 'targs' });
      const statusText = h('span', { class: 'sr-only' });
      const body = h('div', { class: 'tl-tool-body' });
      const el = h('details', { class: 'tl-tool running' },
        h('summary', null, st, nameEl, titleEl, argsEl, statusText, icon('chevR', 'ico-sm chev')), body);
      t = { id, el, st, nameEl, titleEl, argsEl, statusText, body, name: '', title: '', args: '', result: null, success: null, hasResult: false, ended: false, runEnded: false, runId: String(ev.run_id ?? ev.runId ?? '') };
      el.addEventListener('toggle', () => { if (el.open) this.fillTool(t); });
      this.tools.set(id, t);
      this.addStep(this.stepsFor(t.runId), el);
    }
    if (ev.type === 'TOOL_CALL_START') {
      t.name = ev.toolCallName || ev.name || t.name;
      t.title = ev.title || t.title;
    } else if (ev.type === 'TOOL_CALL_ARGS' || ev.type === 'TOOL_CALL_CHUNK') {
      t.args += ev.delta ?? '';
      if (ev.toolCallName) t.name = ev.toolCallName;
    } else if (ev.type === 'TOOL_CALL_END') {
      t.ended = true;
    } else if (ev.type === 'TOOL_CALL_RESULT') {
      t.ended = true;
      t.hasResult = true;
      t.result = ev.content;
      t.success = ev.success;
    }
    this.paintTool(t);
  }

  paintTool(t) {
    const state = t.hasResult ? (t.success === false ? 'fail' : 'ok') : (t.ended || t.runEnded ? 'ended' : 'running');
    t.el.className = `tl-tool ${state}`;
    t.st.replaceChildren(state === 'ok' ? icon('check') : state === 'fail' ? icon('x') : state === 'ended' ? icon('minus') : '');
    t.statusText.textContent = { ok: ' (succeeded)', fail: ' (failed)', ended: ' (finished)', running: ' (running)' }[state];
    t.nameEl.textContent = t.name || 'tool';
    t.titleEl.textContent = t.title && t.title !== t.name ? t.title : '';
    t.argsEl.textContent = argsPreview(t.args, t.title);
    t.el.title = t.title || t.name || '';
    if (t.el.open) this.fillTool(t);
  }

  fillTool(t) {
    const kids = [];
    if (t.args) kids.push(h('div', null, h('div', { class: 'lbl' }, 'Arguments'), h('pre', { class: 'pre' }, prettyJson(t.args))));
    if (t.hasResult) {
      const text = typeof t.result === 'string' ? prettyJson(t.result) : prettyJson(t.result ?? '');
      kids.push(h('div', null, h('div', { class: 'lbl' }, t.success === false ? 'Result · failed' : 'Result'), h('pre', { class: 'pre' }, text || '(empty)')));
    } else {
      kids.push(h('div', { class: 'muted' }, t.ended || t.runEnded ? 'No result recorded.' : 'Running…'));
    }
    t.body.replaceChildren(...kids);
  }

  endTools(runId) {
    for (const t of this.tools.values()) {
      if (!t.hasResult && !t.runEnded && (!runId || !t.runId || t.runId === runId)) { t.runEnded = true; this.paintTool(t); }
    }
  }

  // A turn starts silently: its steps and its one result line carry the timing.
  runStarted(ev) {
    const runId = String(ev.runId ?? ev.run_id ?? '');
    this.runs.set(runId, toMs(ev.at));
  }

  // The failed turn's Retry is the existing resume action; it is refused while the agent is running.
  retryControl() {
    return h('button', { type: 'button', class: 'linkish tl-retry', onclick: (e) => retryTurn(e.currentTarget) }, 'Retry');
  }

  runFinished(ev) {
    const runId = String(ev.runId ?? ev.run_id ?? '');
    const result = ev.result && typeof ev.result === 'object' ? ev.result : {};
    const code = result.exitCode ?? result.exit_code;
    const ok = code == null || Number(code) === 0;
    const start = this.runs.get(runId);
    const took = Number.isFinite(start) && ev.at ? duration(toMs(ev.at) - start) : '';
    this.endTools(runId);
    let usage = '';
    if (result.usage && typeof result.usage === 'object') usage = Object.entries(result.usage).map(([k, v]) => `${k}: ${typeof v === 'object' ? JSON.stringify(v) : v}`).join(', ');
    const group = runId ? this.turnGroups.get(runId) : null;
    if (group) { Object.assign(group, { done: true, ok, took }); this.paintSteps(group); }
    if (ok) {
      if (!group) this.append(h('div', { class: 'tl-run ok', title: usage || null }, h('span', { class: 'lab' }, icon('check', 'ico-xs'), h('b', null, `Worked${took ? ` for ${took}` : ''}`))));
      return;
    }
    // A failed run keeps its real exit code and error one click away. The reason is never invented: only what was recorded.
    const error = [result.error, ev.error, result.stderr].find((x) => typeof x === 'string' && x.trim());
    const facts = [code != null ? `Exit code ${code}` : '', error ? error.trim() : '', usage].filter(Boolean);
    this.append(h('div', { class: 'tl-run err' },
      h('span', { class: 'lab' }, icon('alert', 'ico-xs'), h('b', null, COPY.stoppedEarly)),
      facts.length ? disclosure(`run:${sv.detail?.session?.id || ''}:${runId}`, COPY.details, h('pre', { class: 'tl-run-detail' }, facts.join('\n'))) : null,
      this.retryControl()));
  }

  runError(ev) {
    const runId = String(ev.runId ?? ev.run_id ?? '');
    this.endTools(runId);
    const group = runId ? this.turnGroups.get(runId) : null;
    if (group) { Object.assign(group, { done: true, ok: false }); this.paintSteps(group); }
    const message = typeof ev.message === 'string' ? ev.message.trim() : '';
    this.append(h('div', { class: 'tl-run err' },
      h('span', { class: 'lab' }, icon('alert', 'ico-xs'), h('b', null, COPY.stoppedEarly)),
      message ? disclosure(`runerr:${sv.detail?.session?.id || ''}:${runId}`, COPY.details, h('pre', { class: 'tl-run-detail' }, message)) : null,
      this.retryControl()));
  }

  prompt(ev) {
    const v = ev.value && typeof ev.value === 'object' ? ev.value : { text: ev.value };
    const kind = v.kind || 'prompt';
    const text = typeof v.text === 'string' ? v.text : JSON.stringify(v.text ?? '');
    // Your words already show as a bubble when you sent them; their delivery is a short note.
    const said = this.lastSaid;
    if (said && (kind === 'message' || kind === 'start') && text.includes(said)) {
      this.lastSaid = '';
      this.note('check', '', [h('b', null, kind === 'start' ? 'Started with your message' : 'Sent')], ev.at);
      return;
    }
    const session = sv.detail?.session;
    const direct = kind === 'start' && !!session && session.task_id == null && !session.schedule_id;
    const fromYou = OPERATOR_KINDS.has(kind) || direct;
    if (fromYou) {
      this.append(h('div', { class: 'tl-msg prompt' }, expandable(md(text), `prompt:${ev.id ?? this.rows}`, isLong(text, 10, 900))));
      return;
    }
    // The start prompt is the original request: the title menu opens it. Any other generated prompt stays one click away here.
    if (kind === 'start') return;
    this.append(h('div', { class: 'tl-note tl-generated' }, icon('logo', 'ico-sm'),
      h('details', { class: 'tl-prompt-more' }, h('summary', null, `Show prompt · ${promptKindLabel(kind) || cap(String(kind).replace(/_/g, ' '))}`), md(text))));
  }

  said(ev, text) {
    this.lastSaid = String(text ?? '').trim();
    if (!this.lastSaid) return;
    this.append(h('div', { class: 'tl-msg prompt' },
      expandable(md(this.lastSaid), `said:${ev.id ?? this.rows}`, isLong(this.lastSaid, 10, 900)),
      promoteControl(sv.id, ev.id, () => text)));
  }

  snapshot(ev) {
    const snap = ev.snapshot && typeof ev.snapshot === 'object' ? ev.snapshot : {};
    const wf = shownWorkflow('workflow' in snap ? snap.workflow : snap);
    const cur = wf ? currentStep(wf) : null;
    const bits = wf ? [h('b', null, 'Progress updated'), `: ${wf.title || wf.workflowId || ''}`, ` · ${(WF_STATE[wf.state] || {}).label || wf.state}`, cur ? ` · ${cur.title}` : ''] : [h('b', null, 'Progress updated')];
    this.note('flow', 'wf', bits, ev.at);
  }

  custom(ev) {
    const v = ev.value ?? {};
    const o = v && typeof v === 'object' ? v : {};
    switch (ev.name) {
      case 'krino.questions': {
        const n = Array.isArray(o.questions) ? o.questions.length : o.count;
        this.note('question', 'attn', [h('b', null, 'Asked questions'), o.title ? `: ${o.title}` : '', n ? ` (${plural(n, 'question')})` : ''], ev.at);
        break;
      }
      case 'krino.attention':
        this.note('bell', 'attn', [h('b', null, o.message ? 'Needs attention' : 'Attention cleared'), o.message ? `: ${o.message}` : ''], ev.at);
        break;
      case 'krino.task': {
        const code = o.code || (o.id != null ? `T-${o.id}` : 'Mission');
        this.note('task', '', [h('b', null, code), ` ${o.action || o.status || 'updated'}`, o.title ? ` · ${o.title}` : ''], ev.at);
        break;
      }
      case 'krino.mail':
        this.note('mail', '', [h('b', null, o.to && o.to !== 'all' ? 'Direct message' : 'Channel post'), o.to && o.to !== 'all' ? ` to ${sessionName(o.to) || o.to}` : '', o.subject ? `: ${o.subject}` : ''], ev.at);
        break;
      case 'krino.operator_message':
        this.said(ev, typeof v === 'string' ? v : o.text);
        break;
      case 'krino.answers':
        this.note('check', '', [h('b', null, 'Your answers'), o.round > 1 ? ` (round ${o.round})` : '', o.allow_publish ? ' · publishing allowed' : '',
          Object.hasOwn(DELIVERY_TEXT, o.delivery) ? ` · ${DELIVERY_TEXT[o.delivery].replace(/^Sent\.\s*/, '')}` : ''], ev.at);
        break;
      default:
        this.note('dot', '', [h('b', null, String(ev.name || 'event').replace(/^krino\./, '')), ' ', truncate(typeof v === 'string' ? v : JSON.stringify(v), 160)], ev.at);
    }
  }

  note(iconName, cls, kids, at) {
    const el = h('div', { class: `tl-note ${cls}` }, icon(iconName, 'ico-sm'), h('span', { class: 'txt' }, kids), clockEl(at));
    // Mission and progress notes belong to the turn they happened in, so they fold into its disclosure.
    if ((iconName === 'task' || iconName === 'flow') && this.group && !this.group.done) { this.group.el.appendChild(el); return; }
    this.append(el);
  }

  fromOutput(output) {
    for (const o of output || []) {
      const id = `out:${this.msgs.size}`;
      const m = this.msg({ messageId: id, role: o.role === 'assistant' ? 'assistant' : 'user', at: o.at });
      m.text = String(o.text ?? '');
      m.done = true;
      this.paintMsg(m);
    }
    this.ready();
    this.toBottom(false);
  }
}

// "Hide tools" lives in each turn's disclosure; the choice is one preference shared by every turn.
function hideToolsControl() {
  const input = h('input', { type: 'checkbox', checked: !!ls.get(K.hideTools, false) });
  input.addEventListener('change', () => {
    ls.set(K.hideTools, input.checked);
    $('.sv-timeline')?.classList.toggle('hide-tools', input.checked);
    document.querySelectorAll('.tl-hide-tools input').forEach((other) => { other.checked = input.checked; });
  });
  return h('label', { class: 'check check-sm tl-hide-tools' }, input, h('span', null, 'Hide tools'));
}

export function setLive(state, reason) {
  const el = $('#tl-live');
  el.className = `tl-live ${state === 'on' ? 'on' : state === 'off' ? 'off' : ''}`;
  el.textContent = { on: 'Live', off: 'Reconnecting…', connecting: 'Connecting…', ended: 'Not live' }[state] || '';
  el.title = reason || '';
}

// Moving from one assistant conversation to the next keeps the header in place: it is rebuilt when the new
// detail arrives, and a title menu that was open reopens and reloads its history (renderSessionHead).
export function enterSession(id, keepHead = false) {
  if (sv.id === id) return;
  const kept = keepHead && sv.assistant;
  leaveSession();
  sv.id = id;
  $('#sv-technical').open = String(ls.get(K.technicalOpen, '')) === '1';
  sv.notFound = false;
  sv.tl = new Timeline($('#tl-scroll'), $('#tl-list'), $('#tl-jump'));
  for (const sel of ['#sv-head', '#sv-workflow', '#sv-children', '#sv-messages', '#sv-history', '#sv-runs', '#sv-needs']) {
    if (kept && sel === '#sv-head') continue;
    const el = $(sel);
    el.replaceChildren();
    el.dataset.sig = '';
  }
  $('#sv-original').hidden = true;
  $('#sv-original').replaceChildren();
  if (!kept) $('#sv-head').appendChild(loadingEl('Loading conversation…'));
  $('#sv-msg').value = getDraft(`msg:${id}`) || '';
  setLive('connecting');
  // A load still in flight belongs to the previous timeline and never clears the flag: start this one clean.
  sv.loading = false;
  loadDetail(true);
}

export function leaveSession() {
  sv.streamGen++; // abandons a stream that is still fetching its ticket
  if (sv.es) { sv.es.close(); sv.es = null; }
  clearInterval(sv.mockTimer);
  clearTimeout(sv.retryTimer);
  clearTimeout(sv.stallTimer);
  clearInterval(sv.fallbackTimer);
  sv.tl?.destroy();
  Object.assign(sv, { id: null, assistant: false, detail: null, tl: null, loading: false, lastDetail: 0, lastUpdated: '', notFound: false, title: '' });
}

export async function loadDetail(initial) {
  const id = sv.id;
  if (!id || sv.loading) return;
  const timeline = sv.tl;
  sv.loading = true;
  try {
    const d = await api('GET', `/api/sessions/${enc(id)}`);
    if (sv.tl !== timeline) return;
    sv.detail = d;
    sv.lastDetail = Date.now();
    sv.tl.setRuns(d.runs);
    // Lay out the header and side panels first so the timeline pins to its final height.
    if (initial) renderSession();
    if (initial && !(d.events || []).length && (d.output || []).length) sv.tl.fromOutput(d.output);
    else sv.tl.addMany(d.events || []);
    if (initial) openStream();
    renderSession();
  } catch (err) {
    if (sv.tl !== timeline) return;
    if (err.status === 404) { sv.notFound = true; renderSession(); }
    else if (initial) { sv.tl.ready(); toast(err.message, 'error'); }
  } finally {
    if (sv.tl === timeline) sv.loading = false;
  }
}

export async function backfill() {
  const id = sv.id;
  if (!id || !sv.tl) return;
  // Its own cursor: live events arriving meanwhile must not move it past a page not yet fetched.
  let after = sv.tl.lastId;
  try {
    for (let page = 0; page < 50; page++) {
      const res = await api('GET', `/api/sessions/${enc(id)}/events?after=${enc(after)}`);
      if (sv.id !== id || !sv.tl) return;
      const events = res.events || [];
      for (const ev of events) {
        sv.tl.add(ev);
        const n = Number(ev.id);
        if (Number.isFinite(n) && n > after) after = n;
      }
      if (events.length < 1000) break;
    }
  } catch { /* the next attempt catches up */ }
}

export function onLiveEvent(ev) {
  if (/^RUN_|^STATE_SNAPSHOT$/.test(ev.type) || (ev.type === 'CUSTOM' && ev.name !== 'krino.prompt')) {
    pollSoon();
    if (ev.type === 'CUSTOM' && ev.name === 'krino.questions') setTimeout(() => loadDetail(false), 400);
  }
}

export async function openStream() {
  if (MOCK) { startMockStream(); return; }
  const id = sv.id;
  if (!id) return;
  const gen = ++sv.streamGen;
  const current = () => sv.id === id && sv.streamGen === gen;
  // Poll events meanwhile and try the stream again later.
  const retryLater = () => {
    clearInterval(sv.fallbackTimer);
    clearTimeout(sv.retryTimer);
    clearTimeout(sv.stallTimer);
    sv.fallbackTimer = setInterval(backfill, 3000);
    sv.retryTimer = setTimeout(() => { if (current()) { clearInterval(sv.fallbackTimer); openStream(); } }, 15000);
  };
  // Stall watchdog: the stream must open within 10s, then deliver a
  // message at least every 45s, or it is closed and retried with a fresh
  // ticket. (EventSource reports nothing for a connect stuck in CONNECTING.)
  const armStall = (ms, reason) => {
    clearTimeout(sv.stallTimer);
    sv.stallTimer = setTimeout(() => {
      if (!current()) return;
      es.close();
      if (sv.es === es) sv.es = null;
      setLive('off', reason);
      retryLater();
    }, ms);
  };
  if (typeof EventSource === 'undefined') { setLive('ended'); sv.fallbackTimer = setInterval(backfill, 3000); return; }
  // A short-lived ticket for this session's stream keeps the operator token out of URLs.
  let ticket;
  try {
    ticket = (await api('POST', `/api/sessions/${enc(id)}/stream-ticket`, {})).ticket;
  } catch {
    if (!current()) return;
    setLive('off', 'Could not get a stream ticket — retrying.');
    retryLater();
    return;
  }
  if (!current()) return;
  if (sv.es) { sv.es.close(); sv.es = null; }
  const es = new EventSource(`/api/sessions/${enc(id)}/stream?ticket=${enc(ticket)}`);
  armStall(10000, 'Live stream did not open — retrying.');
  sv.fallbackTimer = setInterval(backfill, 3000);
  backfill(); // catch up now; the stream has not opened yet
  sv.es = es;
  es.onopen = () => {
    setLive('on');
    clearInterval(sv.fallbackTimer);
    armStall(45000, 'Live stream went quiet — retrying.');
    backfill(); // whatever happened while there was no stream
  };
  es.onmessage = (e) => {
    if (sv.id !== id || !sv.tl) return;
    armStall(45000, 'Live stream went quiet — retrying.');
    let ev;
    try { ev = JSON.parse(e.data); } catch { return; }
    if (sv.tl.add(ev)) onLiveEvent(ev);
  };
  // Server heartbeat (named "ping" event every 30s): a healthy idle
  // stream sends no real events, so without this the 45s watchdog above
  // would cycle a live stream. Pings only reset the watchdog.
  es.addEventListener('ping', () => { if (current()) armStall(45000, 'Live stream went quiet — retrying.'); });
  es.onerror = () => {
    if (!current()) { es.close(); return; }
    setLive('off');
    if (es.readyState === EventSource.CLOSED) {
      // The browser gave up (for example an expired ticket): poll events and retry with a new ticket.
      sv.es = null;
      retryLater();
    }
  };
}

export function startMockStream() {
  setLive('on');
  if (mock.session?.session?.id !== sv.id) return;
  const queue = structuredClone(mock.session._mock?.stream || []);
  sv.mockTimer = setInterval(() => {
    const ev = queue.shift();
    if (!ev || !sv.tl) { clearInterval(sv.mockTimer); return; }
    ev.at = new Date(serverNow()).toISOString();
    sv.tl.add(ev);
  }, 1400);
}

export function renderSession() {
  const id = sv.id;
  if (!id) return;
  const deskSession = (desk().sessions || []).find((x) => x.id === id);
  const s = deskSession || sv.detail?.session;
  if (!s) {
    if (sv.notFound || (store.desk && sv.detail === null && !sv.loading)) {
      const head = $('#sv-head');
      if (setSig(head, 'missing')) head.replaceChildren(emptyEl('alert', 'This conversation isn’t here anymore.', 'It may have been archived.', h('a', { class: 'btn btn-sm', href: '#/' }, 'Back home')));
    }
    return;
  }
  const assistant = assistantConversation(id);
  sv.assistant = assistant;
  $('#view-session').classList.toggle('is-assistant', assistant);
  renderSessionHead(s);
  renderNeedsInto($('#sv-needs'), (desk().needs_you || []).filter((n) => n.session_id === id), null, true);
  renderWorkflowPanel(s);
  renderChildren(s);
  // Progress, links and sub-missions sit in one collapsed Activity disclosure; it is absent when there is nothing in it.
  $('#sv-activity-fold').hidden = !$('#sv-workflow').childElementCount && !$('#sv-children').childElementCount;
  renderSessionMessages();
  refreshPromoteSlots();
  renderHistory();
  renderRuns();
  // The hint is read by screen readers only; the visible composer carries no helper text.
  const hint = $('#sv-msg-hint');
  const hintText = s.state === 'running' ? 'Delivered with its next tool call, or when its turn ends. Ctrl+Enter sends.'
    : s.state === 'stopped' ? 'The conversation is stopped. Your message is delivered when it resumes.'
      : `Resumes ${assistant ? 'the assistant' : 'the agent'} with your message. Ctrl+Enter sends.`;
  if (hint.textContent !== hintText) hint.textContent = hintText;
  const replyTo = assistant ? assistantName() : agentLabel(s) || 'the agent';
  $('#sv-msg').placeholder = `Reply to ${replyTo}…`;

  const composerSession = { ...s, ...(sv.detail?.session || {}) };
  if (Array.isArray(deskSession?.queued_messages)) {
    composerSession.queued_messages = deskSession.queued_messages;
  }
  syncSessionComposer(composerSession, assistant ? assistantName() : agentLabel(composerSession) || 'the agent', (snapshot) => {
    if (sv.id === snapshot?.id) {
      sv.detail = { ...(sv.detail || {}), session: { ...(sv.detail?.session || {}), ...snapshot } };
    }
  });
  const updated = String(s.updated_at || s.activity_at || '');
  if (!sv.loading && sv.detail && (updated !== sv.lastUpdated || Date.now() - sv.lastDetail > 15000) && Date.now() - sv.lastDetail > 3000) {
    sv.lastUpdated = updated;
    loadDetail(false);
  }
}

// Retry for a failed turn is the same resume action as the title's Resume; it waits while the agent is running.
function retryTurn(btn) {
  const id = sv.id;
  if (!id || sv.detail?.session?.state === 'running') return;
  act(btn, () => api('POST', `/api/sessions/${enc(id)}/resume`, {}), 'Resuming the agent');
}

// The old conversation stays as history. Only a page still on it follows to the new one: the
// answer is dropped when the connection changed (`act`) or the operator has gone elsewhere.
async function startFreshConversation(btn, from) {
  if (hasPendingSend(from)) { toast('Send or undo the waiting message first.'); return; }
  const res = await act(btn, () => api('POST', '/api/assistant/fresh', { session_id: from }),
    (r) => (r.created ? 'Started a fresh conversation' : 'This conversation is already fresh'));
  if (!res?.session_id || res.session_id === from) return;
  if (route.view === 'session' && route.id === from) location.hash = `#/session/${enc(res.session_id)}`;
}

// The original request is the prompt Krino generated for a mission. It stays out of the transcript and
// is reachable from the overflow menu only.
function originalRequest() {
  const ev = (sv.detail?.events || []).map((e) => (e?.data && typeof e.data === 'object' && !Array.isArray(e.data) ? { ...e.data, ...e } : e))
    .find((e) => e.name === 'krino.prompt' && e.value?.kind === 'start' && typeof e.value?.text === 'string' && e.value.text.trim());
  return ev ? ev.value.text : null;
}

function toggleOriginal(text) {
  const box = $('#sv-original');
  if (!box.hidden) { box.hidden = true; return; }
  box.replaceChildren(
    h('div', { class: 'sv-original-head' }, h('strong', null, COPY.originalRequest), h('span', { class: 'muted' }, ' · generated by Krino'),
      h('button', { type: 'button', class: 'icon-btn', 'aria-label': 'Close the original request', onclick: () => { box.hidden = true; } })),
    h('pre', { class: 'pre sv-original-text' }, text));
  box.hidden = false;
}

function showTechnical() {
  const details = $('#sv-technical');
  details.open = true;
  details.scrollIntoView({ block: 'nearest' });
}

// The status of the conversation itself: a mission uses the one shared mapping, a bare conversation its state.
function sessionStatus(s, task) {
  if (task) return statusKindFor(task, taskItem(task));
  if (s.state === 'running') return 'working';
  if (s.state === 'needs_you' || s.waiting) return 'needs';
  if (s.state === 'stopped') return 'blocked';
  return null;
}

// The title row carries the name, one status pill, one primary action (Stop while working, Resume otherwise)
// and the overflow menu. Goal, facts and activity sit under it as quiet lines.
// The title's one primary action follows the state: Stop while working; otherwise what the conversation
// waits on (access, a question, a result). Resume only when nothing is waiting.
function jumpToNeed(kind) {
  const box = $('#sv-needs');
  const cls = { approval: '.need-approval', review: '.need-review' }[kind];
  const target = (cls && box.querySelector(cls)) || box.querySelector('.need') || box;
  target.scrollIntoView({ block: 'center', behavior: 'smooth' });
  target.querySelector('button, textarea, input')?.focus({ preventScroll: true });
}

function jumpBtn(label, kind) {
  return h('button', { type: 'button', class: 'btn btn-sm btn-primary', 'data-primary': kind, onclick: () => jumpToNeed(kind) }, label);
}

function primaryAction(s, status, needs, resume) {
  if (s.state === 'running') return stopBtn(s.id, 'btn btn-sm', true, 'Stop');
  const has = (kind) => needs.some((n) => needKind(n) === kind);
  if (has('approval')) return jumpBtn('Review access', 'approval');
  if (has('questions') || status === 'needs') return jumpBtn('Answer', 'questions');
  if (has('review') || status === 'review') return jumpBtn('Jump to result', 'review');
  return resume;
}

// The title overflow menu: each entry is offered only when it is valid for this conversation right now.
function menuEntries(s, task, assistant, original, att, fresh, history, hasTechnical) {
  const owner = task?.owner_session;
  const writeback = task && isAccepted(task) ? task.tracker?.writeback : null;
  const code = task ? (task.code || `T-${task.id}`) : '';
  return [
    original ? h('button', { type: 'button', class: 'btn btn-sm', 'data-menu': 'original', onclick: () => toggleOriginal(original) }, 'View original request') : null,
    task && owner != null && String(owner) !== String(s.id)
      ? h('a', { class: 'btn btn-sm', 'data-menu': 'current', href: `#/session/${enc(owner)}` }, 'Open current conversation') : null,
    task ? h('button', { type: 'button', class: 'btn btn-sm', 'data-menu': 'attempt', onclick: () => openTask(task.id) }, 'Attempt details and evidence') : null,
    !assistant ? h('button', { type: 'button', class: 'btn btn-sm', 'data-menu': 'change', onclick: () => { $('#sv-pill-pop').hidden = false; $('#sv-pill').setAttribute('aria-expanded', 'true'); } }, 'Change agent or permission') : null,
    writeback?.state === 'failed' ? retryWritebackBtn(task) : null,
    task && isAccepted(task) ? reopenControl(task, `${code} reopened`, () => pollSoon()) : null,
    terminalBtn(s.id, 'btn btn-sm', 'Open in terminal'),
    task && task.status !== 'cancelled' && !isAccepted(task) ? cancelMissionBtn(task.id, task.id, 'mission') : null,
    att && att.message ? clearAttentionBtn(s.id, 'Clear attention') : null,
    hasTechnical ? h('button', { type: 'button', class: 'btn btn-sm', 'data-menu': 'technical', onclick: showTechnical }, 'Technical details') : null,
    fresh,
    history ? h('div', { class: 'sv-history' }, h('p', { class: 'sv-sub' }, 'Earlier conversations'), history) : null,
  ];
}

function retryWritebackBtn(task) {
  const btn = h('button', { type: 'button', class: 'btn btn-sm', 'data-menu': 'writeback' }, 'Retry GitHub update');
  btn.addEventListener('click', () => act(btn, () => retryWriteback(task.id), retryNote).then((r) => { if (r) pollSoon(); }));
  return btn;
}

export function renderSessionHead(s) {
  const box = $('#sv-head');
  const task = sessionMission(s);
  const parent = s.parent_id ? sessionById(s.parent_id) : null;
  const sched = s.schedule_id ? scheduleById(s.schedule_id) : null;
  const att = typeof s.attention === 'string' ? { message: s.attention } : s.attention;
  const assistant = assistantConversation(s.id);
  const currentAssistant = isAssistantSession(s.id);
  const archived = currentAssistant && desk().agents?.some(a => a.id === s.agent_id && a.archived);
  const needs = (desk().needs_you || []).filter((n) => n.session_id === s.id);
  const pendingDecision = currentAssistant && needs.some(n => {
    const kind = needKind(n);
    return kind === 'questions' || kind === 'settled' || kind === 'approval' || kind === 'watch_budget' || kind === 'message_budget';
  });
  const status = sessionStatus(s, task);
  const original = originalRequest();
  const tierSpec = [s.model, task?.model].find((v) => v?.startsWith('tier:'));
  const tier = tierSpec?.slice(5);
  const model = tier && (!s.model || s.model === tierSpec) ? runtimeTiers(s.tool)?.[tier] : s.model;
  // The Inbox card shows the attention message; the banner covers a desk without one.
  const attCard = needs.some((n) => needKind(n) === 'attention');
  const sig = sigOf(s.name, s.state, s.waiting, s.activity, s.activity_at, s.draining, s.quarantine_reason, s.workspace, s.project, s.project_id, s.tool, s.model, s.permissions, s.origin, att, attCard,
    task && [task.code, task.title, task.status, task.done_when, task.owner_session, task.tracker?.writeback?.state, isAccepted(task), status], model, tier, currentAssistant, hasPendingSend(s.id), parent && [parent.id, parent.name], sched && sched.name, s.runs, wsName(s.workspace),
    s.agent_id, s.agent_name, s.message_budget, s.message_budget_scope, assistant, assistant && assistantName(), assistant && assistantSessionId(),
    assistant && [s.pending, (s.queued_messages || []).length, archived, pendingDecision], original, (sv.detail?.runs || []).length, (sv.detail?.messages || []).length, needs.map(needKind).join(','));
  if (box.dataset.sig === sig || busy(box)) return;
  box.dataset.sig = sig;
  const { code, name } = splitName(s, task);
  const heading = assistant ? assistantName() : task?.title || name;
  sv.title = heading;
  updateTitle();
  // Runtime facts (CLI, model, permission) live in the composer pill, not under the title.
  const facts = [];
  const agent = agentLabel(s);
  if (agent && !assistant) facts.push(agentChip(s.agent_id, agent));
  if (sessionProject(s)) facts.push(h(s.project_id != null ? 'a' : 'span', {
    class: 'chip', href: s.project_id != null ? `#/projects/${enc(s.project_id)}${task ? '' : '/conversations'}` : null, title: wsPath(sessionProject(s)),
  }, icon('folder', 'ico-xs'), wsName(sessionProject(s))));
  if (s.workspace && normPath(wsPath(s.workspace)) !== normPath(wsPath(sessionProject(s)))) {
    facts.push(h('span', { class: 'chip chip-outline', title: `Execution folder: ${wsPath(s.workspace)}` }, icon('folder', 'ico-xs'), basename(wsPath(s.workspace))));
  }
  if (parent) facts.push(h('a', { class: 'chip', href: `#/session/${enc(parent.id)}` }, icon('arrowL', 'ico-xs'), `Started by ${truncate(sessionTitle(parent) || 'parent', 40)}`));
  if (sched) facts.push(h('span', { class: 'chip' }, icon('calendar', 'ico-xs'), sched.name));
  if (s.origin === 'wired') facts.push(h('span', { class: 'chip chip-outline', title: `Started by you outside ${names().product}` }, 'wired'));
  if (typeof s.runs === 'number') facts.push(h('span', { class: 'chip chip-outline' }, plural(s.runs, 'turn')));

  const resume = h('button', { type: 'button', class: 'btn btn-sm', disabled: s.state === 'running', title: s.state === 'running' ? 'Already running' : 'Resume the native conversation' }, icon('resume'), 'Resume');
  resume.addEventListener('click', () => act(resume, () => api('POST', `/api/sessions/${enc(s.id)}/resume`, {}), 'Resuming the agent'));
  const primary = primaryAction(s, status, needs, resume);
  const freshBlock = !currentAssistant ? null
    : hasPendingSend(s.id) ? 'Send or undo the waiting message first.'
    : archived ? `${assistantName()} is turned off.`
    : s.state === 'running' ? `${assistantName()} is working. Wait for it to finish first.`
    : s.pending || (s.queued_messages || []).length ? `${assistantName()} still has words waiting to be delivered.`
    : s.state === 'needs_you' || s.waiting ? `${assistantName()} is waiting for you. Answer in Inbox first.`
    : s.attention || pendingDecision ? 'There is a decision waiting in Inbox.'
    : s.runs === 0 ? 'This conversation is already fresh.' : null;
  const history = currentAssistant ? h('div', { class: 'sv-history-links' }) : null;
  // Only valid actions are offered: a fresh conversation only when one can start.
  const fresh = currentAssistant && !freshBlock ? h('button', { type: 'button', class: 'btn btn-sm',
    title: 'Start a new conversation. The current one stays under Earlier conversations.' }, 'Start a fresh conversation') : null;
  if (fresh) fresh.addEventListener('click', () => startFreshConversation(fresh, s.id));
  const hasTechnical = !!((sv.detail?.runs || []).length || (sv.detail?.messages || []).length);
  const menu = h('details', { class: 'sv-menu' },
    h('summary', { class: 'btn btn-sm', 'aria-label': 'More actions', title: 'More actions' }, '⋯'),
    h('div', { class: 'more-list sv-menu-list' }, menuEntries(s, task, assistant, original, att, fresh, history, hasTechnical)));
  if (history) menu.addEventListener('toggle', () => { if (menu.open) void earlierLinks(history); });

  const titleRow = h('div', { class: 'sv-titlebar' },
    h('div', { class: 'sv-title' },
      code ? h('button', { class: 'chip chip-code', title: 'Mission details', onclick: () => openTask(task.id) }, code) : null,
      h('h1', null, heading)),
    status ? statusPill(status) : null,
    h('div', { class: 'sv-actions' }, primary, menu));
  const lines = [titleRow];
  if (assistant) {
    lines.push(h('p', { class: 'sv-sub' }, `${currentAssistant ? 'Your assistant' : 'Earlier assistant conversation'} · ${ASSISTANT_STATE[s.state] || 'ready'}`));
  }
  if (task?.done_when) lines.push(h('p', { class: 'sv-goal' }, h('span', { class: 'muted' }, `${COPY.goal}: `), task.done_when));
  if (facts.length) lines.push(h('div', { class: 'sv-facts' }, facts));
  if (att && att.message && !attCard) {
    const url = safeUrl(att.url);
    lines.push(h('div', { class: 'sv-attention', role: 'note' }, icon('bell'), h('div', { class: 'grow' }, md(att.message)),
      url ? h('a', { class: 'btn btn-sm', href: url, target: '_blank', rel: 'noopener noreferrer' }, icon('external'), `Open ${hostOf(url)}`) : null));
  }
  // The mission can be cancelled while the agent's own stop was never confirmed: say so, and offer the retry.
  if (s.remote_stop) {
    lines.push(h('div', { class: 'sv-attention', role: 'note', 'data-remote-stop': '' }, icon('bell'),
      h('div', { class: 'grow' }, 'The agent has not confirmed that it stopped, so it may still be running, and this session cannot take new work. Retry stop resends the request only while Krino still holds the connection; after a restart it cannot, and the way on is to reassign the mission or start a fresh conversation.'),
      stopBtn(s.id, 'btn btn-sm', true, 'Retry stop')));
  }
  lines.push(h('div', { class: 'sv-activity' }, h('span', { class: 'act', title: activityText(s) }, activityText(s)), timeEl(s.activity_at || s.updated_at)));
  // A rebuild keeps the overflow menu open: its history loads on the toggle, so a menu that was open
  // is reopened and reloads instead of showing an empty history.
  const wasOpen = !!box.querySelector('.sv-menu[open]');
  box.replaceChildren(h('div', { class: `sv-head-inner${assistant ? ' sv-assistant' : ''}` }, ...lines));
  if (wasOpen) { const again = box.querySelector('.sv-menu'); if (again) again.open = true; }
}

export function renderWorkflowPanel(s) {
  const box = $('#sv-workflow');
  const task = sessionMission(s);
  if (task) {
    const report = task.owner_session === s.id ? missionReport(task) : null;
    const prior = task.owner_session !== s.id ? workflows(s.workflow).all : [];
    const children = (desk().tasks || []).filter((t) => t.parent_id === task.id);
    if (busy(box) || !setSig(box, sigOf(task.id, task.done_when, report, prior, children))) return;
    const panel = (title, body) => h('section', { class: 'card panel' },
      h('div', { class: 'panel-head' }, h('h2', null, title)), body);
    // Only what exists is shown: the goal is already a line under the title, and an empty section is not rendered.
    const links = report ? progressLinks(report) : [];
    box.replaceChildren(...[
      report ? panel('Progress', workflowCard(report, `wf:${s.id}:${report.workflowId}`, true, false)) : null,
      links.length ? panel('Links', h('div', { class: 'wf-links' }, links)) : null,
      prior.length ? details(`wf:${s.id}:past-owner`, false, 'earlier', 'Earlier progress in this conversation',
        prior.map((w) => workflowCard(w, `wf:${s.id}:${w.workflowId}`, true, false))) : null,
      children.length ? panel('Sub-missions', children.map((t) => h('button', { class: 'btn btn-sm', onclick: () => openTask(t.id) }, `${t.code} ${t.title}`))) : null,
    ].filter(Boolean));
    return;
  }
  const { current, all } = workflows(s.workflow);
  const main = current || all[0] || null;
  const earlier = all.filter((w) => w !== main);
  const sig = sigOf(main, earlier.map((w) => [w.workflowId, w.revision, w.state, w.updatedAt]));
  if (box.dataset.sig === sig || busy(box)) return;
  box.dataset.sig = sig;
  if (!main) { box.replaceChildren(); return; }
  const card = workflowCard(main, `wf:${s.id}:${main.workflowId}`);
  if (earlier.length) {
    card.appendChild(details(`wf:${s.id}:earlier`, false, 'earlier', `Earlier workflows (${earlier.length})`,
      earlier.map((w) => details(`wf:${s.id}:e:${w.workflowId}`, false, 'earlier',
        [w.title || w.workflowId, ' · ', (WF_STATE[w.state] || {}).label || w.state],
        workflowCard(w, `wf:${s.id}:${w.workflowId}`, true)))));
  }
  box.replaceChildren(card);
}

export function renderChildren(s) {
  const box = $('#sv-children');
  const fromDesk = (desk().sessions || []).filter((c) => c.parent_id === s.id);
  const list = fromDesk.length ? fromDesk : (sv.detail?.children || []);
  const sig = sigOf(list, list.map((c) => [ui.msgOpen.has(c.id), taskById(c.task_id)?.code]));
  if (box.dataset.sig === sig || busy(box)) return;
  box.dataset.sig = sig;
  if (!list.length) { box.replaceChildren(); return; }
  box.replaceChildren(h('section', { class: 'card panel', 'aria-label': 'Child sessions' },
    h('div', { class: 'panel-head' }, icon('bot'), h('h2', null, 'Started by this agent'), h('span', { class: 'count-pill' }, list.length)),
    h('div', { class: 'mini-list' }, list.map((c) => agentCard(c, 1)))));
}

export function renderSessionMessages() {
  const box = $('#sv-messages');
  if (!sv.detail) return;
  const messages = sv.detail.messages || [];
  const sig = sigOf(messages);
  if (box.dataset.sig === sig || busy(box)) return;
  box.dataset.sig = sig;
  const feed = h('div', { class: 'feed message-thread' });
  renderMailFeed(feed, messages, 'No direct messages in this conversation yet.', true);
  box.replaceChildren(h('section', { class: 'card panel', 'aria-label': 'Direct messages' },
    h('div', { class: 'panel-head' }, icon('mail'), h('h2', null, 'Direct messages')), feed));
}

export function answerText(q) {
  const a = q.answer && typeof q.answer === 'object' ? q.answer : null;
  if (!a) return q.withdrawn ? 'Withdrawn' : 'No answer';
  switch (a.kind) {
    case 'choice': {
      const id = a.choice_id ?? a.choiceId;
      return q.choices.find((c) => c.id === String(id))?.label || String(id ?? 'Choice');
    }
    case 'own': return a.words || '(own words)';
    case 'agent': return 'Left to the agent';
    case 'owner': return `Left for ${q.owner || 'the owner'}`;
    case 'skipped': return 'Skipped';
    default: return cap(a.kind || 'answered');
  }
}

export function renderHistory() {
  const box = $('#sv-history');
  const pending = new Set((desk().needs_you || []).filter((n) => n.session_id === sv.id && n.set_id).map((n) => n.set_id));
  const sets = (sv.detail?.questions || []).filter((set) => !pending.has(set.set_id ?? set.id) && set.state !== 'open');
  const sig = sigOf(sets);
  if (box.dataset.sig === sig || busy(box)) return;
  box.dataset.sig = sig;
  if (!sets.length) { box.replaceChildren(); return; }
  box.replaceChildren(h('section', { class: 'card panel', 'aria-label': 'Earlier questions' },
    h('div', { class: 'panel-head' }, icon('question'), h('h2', null, 'Earlier questions'), h('span', { class: 'count-pill' }, sets.length)),
    sets.map((set) => {
      const sid = set.set_id ?? set.id;
      const qs = (set.questions || []).map(normQuestion);
      return details(`hist:${sid}`, false, 'qhist',
        [h('span', { class: 'grow' }, set.title || 'Questions'), set.round > 1 ? h('span', { class: 'chip chip-outline' }, `Round ${set.round}`) : null, h('span', { class: 'chip' }, set.state || '')],
        h('div', { class: 'qa' },
          set.summary ? h('div', { class: 'qa-row' }, md(set.summary)) : null,
          qs.map((q) => h('div', { class: q.withdrawn ? 'qa-row withdrawn' : 'qa-row' }, h('div', { class: 'qh' }, q.headline || q.id), h('div', { class: 'qv' }, answerText(q))))));
    })));
}

export function renderRuns() {
  const box = $('#sv-runs');
  const runs = (sv.detail?.runs || []).slice().sort((a, b) => (Number(b.id) || 0) - (Number(a.id) || 0));
  const sig = sigOf(runs);
  if (box.dataset.sig === sig || busy(box)) return;
  box.dataset.sig = sig;
  if (!runs.length) { box.replaceChildren(); return; }
  const rows = runs.map((r) => {
    const took = r.ended_at ? duration(toMs(r.ended_at) - toMs(r.started_at)) : 'running';
    const code = r.exit_code;
    const result = code == null ? (r.ended_at ? r.outcome || '—' : '…') : `exit ${code}${r.outcome ? ` · ${r.outcome}` : ''}`;
    return h('tr', null,
      h('td', null, String(r.id)), h('td', null, RUN_KIND[r.kind] || r.kind || ''), h('td', null, clock(r.started_at)), h('td', null, took),
      h('td', { class: code == null ? '' : Number(code) === 0 ? 'good' : 'bad' }, result), h('td', null, permLabel(r.permissions)));
  });
  box.replaceChildren(h('section', { class: 'card panel', 'aria-label': 'Turns' },
    h('div', { class: 'panel-head' }, h('h2', null, 'Turns'), h('span', { class: 'count-pill' }, runs.length)),
      h('div', { style: 'overflow-x:auto;margin-top:8px' }, h('table', { class: 'run-table' },
        h('thead', null, h('tr', null, ['Turn', 'Kind', 'Started', 'Took', 'Result', 'Mode'].map((c) => h('th', { scope: 'col' }, c)))),
        h('tbody', null, rows)))));
}

export function setupComposer() {
  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && !$('#sv-pill-pop').hidden) {
      $('#sv-pill-pop').hidden = true;
      $('#sv-pill').setAttribute('aria-expanded', 'false');
      $('#sv-pill').focus();
    }
    const menu = $('#sv-head .sv-menu[open]');
    if (event.key === 'Escape' && menu) {
      menu.open = false;
      menu.querySelector('summary').focus();
    }
  });
  // Picking an action closes the title menu; a click elsewhere closes it and the composer pill's popover.
  const pill = $('#sv-pill');
  const pop = $('#sv-pill-pop');
  const setPill = (open) => { pop.hidden = !open; pill.setAttribute('aria-expanded', String(open)); };
  pill.addEventListener('click', () => setPill(pop.hidden));
  document.addEventListener('click', (event) => {
    const menu = $('#sv-head .sv-menu[open]');
    const inPanel = event.target.closest?.('[data-act], [data-reopen]');
    if (menu && (!menu.contains(event.target) || (event.target.closest('.sv-menu-list button') && !inPanel))) menu.open = false;
    if (!pop.hidden && !pop.contains(event.target) && event.target !== pill && !event.target.closest?.('.sv-menu-list')) setPill(false);
  });
  const form = $('#sv-composer');
  const ta = $('#sv-msg');
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const id = sv.id;
    const text = composeText(ta);
    if (!id) return;
    if (!text) { ta.focus(); return; }
    sendWithUndo(id, text);
  });
  window.addEventListener('pending-message-change', () => {
    const s = sv.id && sessionById(sv.id);
    if (s) renderSessionHead(s);
  });
  // Ctrl/Cmd+Enter always sends. Enter inserts a new line unless the person chose Enter-to-send in the pill's popover.
  const enterSends = $('#sv-enter-sends');
  enterSends.checked = ls.get(K.enterSends, false) === true;
  enterSends.addEventListener('change', () => ls.set(K.enterSends, enterSends.checked));
  ta.addEventListener('keydown', (e) => {
    if (e.isComposing || e.key !== 'Enter') return;
    if (e.ctrlKey || e.metaKey || (enterSends.checked && !e.shiftKey && !e.altKey)) {
      e.preventDefault();
      form.requestSubmit();
    }
  });
  ta.addEventListener('input', () => { if (sv.id) setDraft(`msg:${sv.id}`, ta.value); autoGrow(ta, 200); });
  form.addEventListener('submit', () => setTimeout(() => autoGrow(ta, 200), 0));
  $('.sv-timeline').classList.toggle('hide-tools', !!ls.get(K.hideTools, false));
}

// ---------- ask box (the Krino assistant) ----------


export function autoGrow(ta, max = 200) {
  ta.style.height = 'auto';
  let need = ta.scrollHeight;
  // An empty box is as tall as its placeholder, so a wrapped placeholder is never cut off.
  if (!ta.value && ta.placeholder) {
    ta.value = ta.placeholder;
    need = ta.scrollHeight;
    ta.value = '';
  }
  ta.style.height = `${Math.min(need + 2, max)}px`;
}

export function focusAsk() {
  const ta = [$('#ask-input'), $('#sv-msg')].find((el) => el && el.offsetParent !== null);
  if (!ta) return;
  ui.focusAsk = false;
  ta.focus({ preventScroll: true });
  ta.scrollIntoView({ block: 'center' });
}

export function talkToAssistant() {
  ui.focusAsk = true;
  if (route.view === 'assistant') focusAsk(); else location.hash = '#/assistant';
}

export function renderAsk() {
  const foot = $('#ask-foot');
  const sid = assistantSessionId();
  const s = sid ? sessionById(sid) : null;
  if (!setSig(foot, sigOf(sid, s?.state, s?.waiting, s?.activity, s?.draining, s?.quarantine_reason))) return;
  const status = s?.draining || s?.quarantine_reason ? h('span', { class: 'ask-status warn' }, activityText(s))
    : s?.state === 'running' ? h('span', { class: 'ask-status run' }, h('span', { class: 'dot' }), 'Working on it…')
    : s?.state === 'needs_you' ? h('span', { class: 'ask-status warn' }, h('span', { class: 'dot' }), 'Needs you')
      : null;
  foot.replaceChildren(...[
    status,
    sid ? h('a', { class: 'ask-open', href: `#/session/${enc(sid)}` }, 'Open conversation', icon('arrowR', 'ico-sm')) : null,
  ].filter(Boolean));
}

export function setupAsk() {
  const form = $('#ask-form');
  const ta = $('#ask-input');
  ta.value = getDraft('ask') || '';
  let resizeTimer = 0;
  window.addEventListener('resize', () => { clearTimeout(resizeTimer); resizeTimer = setTimeout(() => { if (route.view === 'assistant' && !$('#sec-ask').hidden) autoGrow(ta); }, 120); });
  ta.addEventListener('input', () => { setDraft('ask', ta.value); autoGrow(ta); });
  ta.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.shiftKey && !e.isComposing) { e.preventDefault(); form.requestSubmit(); }
  });
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const text = composeText(ta);
    if (!text) { ta.focus(); return; }
    sendWithUndo(null, text);
    autoGrow(ta);
  });
}
