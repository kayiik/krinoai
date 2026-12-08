import { $, K, POLL_MS, activeProject, desk, enc, firstLine, h, inProject, ls, needTag, readRun, route, sessionName, truncate } from './core.js';
import { needFolder, needKind, scopeGroup } from './inbox.js';
import { resetStepInspector, selectStep, selectedStep, stepInspector } from './workflows.js';

// The right-hand side of Home: two read-only cards over the desk snapshot, what needs the operator and what is working now.
const state = { sig: '' };

export const inspectorOpen = () => ls.get(K.inspector, true) !== false;

function applyOpen() {
  const open = inspectorOpen();
  const panel = $('#inspector');
  panel.classList.toggle('collapsed', !open);
  $('#inspector-body').hidden = !open;
  const btn = $('#inspector-toggle');
  btn.setAttribute('aria-expanded', String(open));
  btn.textContent = open ? 'Hide inspector' : 'Show inspector';
  state.sig = '';
  renderInspector();
}

export function setupInspector() {
  $('#inspector-toggle').addEventListener('click', () => {
    ls.set(K.inspector, !inspectorOpen());
    applyOpen();
  });
  applyOpen();
}

const NEED_ASK = {
  questions: 'The agent has questions for you.',
  attention: 'The agent wants you to look at something.',
  message_budget: 'Choose whether the agent may keep waking itself.',
  watch_budget: 'Choose whether checking in may continue.',
  routine_paused: 'A routine stopped after repeated failures.',
  approval: 'Waiting for your go-ahead.',
  workflow_gate: 'Waiting for your decision.',
  review: 'Waiting for your review.',
  settled: 'Ready for you to start the work.',
  stalled: 'The agent stopped before finishing.',
  blocked_mission: 'The mission can’t continue yet.',
};
function askOf(n, kind) {
  if (kind === 'approval') return n.scope_kind === 'dir_access'
    ? 'Approve or deny folder access. Open Inbox for the full request.'
    : n.scope_kind ? 'Approve or deny an action. Open Inbox for the full request.' : NEED_ASK.approval;
  const q = Array.isArray(n.questions) ? n.questions[0]?.headline : null;
  const text = q || n.prompt || n.title || n.message || n.detail || n.reason || n.result;
  return firstLine(String(text || '')) || NEED_ASK[kind] || 'Waiting for you.';
}

const inScope = (n) => { const project = activeProject(); if (!project) return true; const f = needFolder(n); return !f || inProject(f, project); };

// Groups whose cards all sit outside the chosen project drop out; a card with no known folder stays.
function scopedGroups() {
  const d = desk();
  const groups = Array.isArray(d.grouped_needs) ? d.grouped_needs
    : (d.needs_you || []).map((n, i) => ({ group_id: `card:${i}`, kind: 'standalone', title: null, code: null, items: [n], checklist: [] }));
  return groups.map((g) => scopeGroup(g, inScope)).filter((g) => g.items.length);
}

function needsCard() {
  const groups = scopedGroups();
  const total = groups.reduce((sum, g) => sum + g.items.length, 0);
  const row = (kind, ask) => h('li', { class: 'insp-ask' }, h('span', { class: 'insp-tag', 'data-need-tag': '' }, needTag(kind)), ' ', truncate(ask, 110));
  const body = total ? [
    ...groups.map((g) => h('div', { class: 'insp-item' },
      g.code || g.title ? h('div', { class: 'insp-title' }, [g.code, g.title].filter(Boolean).join(' · ')) : null,
      h('ul', { class: 'insp-steps' }, g.checklist.length
        ? g.checklist.map((c) => {
            const label = String(c.label || NEED_ASK[c.kind] || 'Waiting for you.');
            if (c.kind === 'approval' && label.includes('Open Inbox for the full request.')) {
              const base = label.replace(/\. Open Inbox for the full request\.$/, '');
              const item = row(c.kind, base ? `${base}. ` : label);
              item.append(h('span', { class: 'hint' }, 'Open Inbox for the full request.'));
              return item;
            }
            return row(c.kind, label);
          })
        : g.items.map((n) => row(needKind(n), askOf(n, needKind(n))))))),
  ] : [h('p', { class: 'muted' }, 'Nothing needs you right now.')];
  body.push(h('a', { class: 'btn btn-sm', href: '#/inbox' }, 'Open Inbox'));
  return [h('div', { class: 'insp-card-head' }, h('h3', null, 'Needs you'), total ? h('span', { class: 'count-pill' }, total) : null), ...body];
}

// Home's light projection carries no definition or receipts, so a selected step's full run is fetched on demand.
// Each fetch owns a token, so a slow response for an older request never overwrites a newer one.
let fullRun = null;
const runStamp = (r) => JSON.stringify([r.updated_at, (r.steps || []).map((s) => [s.id, s.attempt, s.status, s.refs, s.ref_preview])]);
// Recorded events accumulate under a running step without touching its row, so only an active selected step re-reads.
const ACTIVE_STEP = new Set(['running', 'cancelling', 'waiting_for_cleanup']);

function visibleStep(r) {
  const project = activeProject();
  const key = r && selectedStep(r.id);
  if (!key || r.status !== 'running' || route.view !== 'home' || !inspectorOpen()
    || (project && !inProject(r.workspace, project))) return null;
  return latestSteps(r).find((s) => s.step_key === key);
}

const detailScope = (r, step) => JSON.stringify([activeProject(), r.id, step.step_key, step.id, step.attempt]);
const currentRun = (id) => (desk().workflow_runs || []).find((run) => run.id === id);

function loadFullRun(r, force = false) {
  const step = visibleStep(r);
  if (!step) return;
  const scope = detailScope(r, step);
  const stamp = runStamp(r);
  const cur = fullRun?.scope === scope ? fullRun : null;
  if (cur?.refreshing || cur?.state === 'loading') return;
  const refresh = !force && cur?.stamp === stamp && ACTIVE_STEP.has(step.status) && cur.state === 'ready' && Date.now() - cur.fetchedAt >= POLL_MS;
  if (cur?.stamp === stamp && !force && !refresh) return;
  const token = {};
  // A changed run never keeps showing the earlier fetch as if it were current; a plain refresh keeps showing it meanwhile.
  fullRun = refresh ? { ...cur, token, refreshing: true } : { scope, stamp, token, state: 'loading' };
  readRun(r.id).then((data) => ({ run: data.run }), (err) => ({ error: err.message })).then((result) => {
    if (fullRun?.token !== token) return;
    const current = currentRun(r.id);
    const selected = visibleStep(current);
    if (!selected || detailScope(current, selected) !== scope) { fullRun = null; return; }
    if (runStamp(current) !== stamp) fullRun = null;
    else if (refresh && !result.run) fullRun = { ...cur, refreshing: false, fetchedAt: Date.now(), refreshError: result.error };
    else fullRun = { scope, stamp, state: result.run ? 'ready' : 'error', run: result.run, error: result.error, fetchedAt: Date.now() };
    state.sig = '';
    renderInspector();
  });
}

function activeRunInspector(r) {
  const step = visibleStep(r);
  if (!step) return null;
  loadFullRun(r);
  const entry = fullRun?.stamp === runStamp(r) ? fullRun : null;
  if (entry?.state === 'ready' && entry.run) {
    return h('div', null, entry.refreshError ? h('p', { class: 'hint hint-warn', role: 'alert' }, `Live telemetry could not be refreshed (${entry.refreshError}); showing the last loaded details.`) : null,
      stepInspector(entry.run, step.step_key, () => { if (fullRun?.scope === entry.scope) renderInspector(); }, 'home'));
  }
  return entry?.state === 'error' ? h('div', null, h('p', { class: 'hint hint-warn', role: 'alert' }, `Step details unavailable: ${entry.error}`),
    h('button', { type: 'button', class: 'btn btn-xs', onclick: () => loadFullRun(currentRun(r.id), true) }, 'Try again'))
    : h('p', { class: 'hint' }, 'Loading step details…');
}

function workingCard() {
  const d = desk();
  const flows = new Map((d.workflows || []).map((w) => [w.id, w]));
  const project = activeProject();
  const runs = (d.workflow_runs || []).filter((r) => r.status === 'running' && inProject(r.workspace, project));
  const working = (d.sessions || []).filter((s) => s.state === 'running' && inProject(s.project || s.workspace, project));
  if (!runs.some(visibleStep)) fullRun = null;
  const kids = [];
  for (const r of runs) {
    kids.push(h('div', { class: 'insp-item' },
      h('a', { class: 'insp-title', href: `#/workflow-run/${enc(r.id)}` }, flows.get(r.workflow_id)?.name || r.workflow_name || `Run ${r.id}`),
      h('ul', { class: 'insp-steps' }, latestSteps(r).map((s) => h('li', null,
        h('button', { type: 'button', class: 'linkish insp-step', 'data-run-id': r.id, 'data-step-key': s.step_key,
          'aria-pressed': String(selectedStep(r.id) === s.step_key),
          'aria-label': `${s.step_key}, ${s.status}${s.attempt != null ? `, latest attempt ${s.attempt}` : ''}`,
          onclick: () => {
            const next = selectedStep(r.id) === s.step_key ? null : s.step_key;
            selectStep(r.id, next);
            state.sig = ''; renderInspector();
          } }, `${s.step_key}: `,
        h('span', { class: `insp-state st-${s.status}` }, String(s.status)), s.attempt > 1 ? ` · attempt ${s.attempt}` : null)))),
      activeRunInspector(r)));
  }
  for (const s of working) {
    kids.push(h('div', { class: 'insp-item' },
      h('a', { class: 'insp-title', href: `#/session/${enc(s.id)}` }, sessionName(s.id) || 'Conversation'),
      h('p', { class: 'muted' }, truncate(String(s.activity || 'Working'), 120))));
  }
  const total = runs.length + working.length;
  return [h('div', { class: 'insp-card-head' }, h('h3', null, 'Working now'), total ? h('span', { class: 'count-pill' }, total) : null),
    ...(kids.length ? kids : [h('p', { class: 'muted' }, 'Nothing is running right now.')])];
}

// Latest attempt of each step key in a projected run.
function latestSteps(run) {
  const latest = new Map();
  for (const s of run.steps || []) if (!latest.has(s.step_key) || s.attempt > latest.get(s.step_key).attempt) latest.set(s.step_key, s);
  return [...latest.values()];
}

export function leaveInspector() {
  fullRun = null;
  state.sig = '';
  resetStepInspector();
  $('#insp-needs').replaceChildren();
  $('#insp-working').replaceChildren();
}

export function renderInspector() {
  if (route.view !== 'home') return;
  if (!inspectorOpen()) { leaveInspector(); return; }
  const needs = h('div', null, needsCard());
  const working = h('div', null, workingCard());
  const sig = JSON.stringify([activeProject(), needs.textContent, working.textContent,
    [...working.querySelectorAll('[data-preview-key]')].map((e) => e.dataset.previewKey),
    [...working.querySelectorAll('[aria-pressed="true"]')].map((e) => [e.dataset.runId, e.dataset.stepKey])]);
  if (sig === state.sig) return;
  state.sig = sig;
  const active = document.activeElement?.closest?.('.insp-step');
  const focus = active ? [active.dataset.runId, active.dataset.stepKey] : null;
  $('#insp-needs').replaceChildren(...needs.childNodes);
  $('#insp-working').replaceChildren(...working.childNodes);
  if (focus) {
    [...document.querySelectorAll('.insp-step')].find((b) => b.dataset.runId === focus[0] && b.dataset.stepKey === focus[1])?.focus();
  }
}
