import { $, $$, names as personal, plainProgress, resolveModelSpec, ApiError, K, MOCK, PERM_LABEL, TOOL_LABEL, WAITING_TEXT, act, cancelMissionRequest, activeProject, add, addonById, allProjects, agentById, agentChip, agentLabel, api, assistantName, assistantSessionId, auth, busy, byName, cap, clockEl, confirmBtn, count, deliveryText, desk, details, emptyEl, enc, expandable, expanded, extLink, firstLine, focusVisible, getDraft, h, icon, inProject, inline, isAssistantSession, isDefaultAgent, isLong, isSignedIn, loadingEl, ls, md, missionAgents, modelPicker, normPath, permLabel, plural, pollSoon, projectList, reconcile, render, route, runtimeList, runtimeTiers, safeUrl, scheduleById, sessionById, sessionName, sessionProject, sessionTitle, setDraft, setSig, sigOf, splitName, stateBadge, store, taskById, taskCode, technicalDetails, timeEl, toMs, toast, toolLabel, truncate, ui, wsName, wsPath } from './core.js';
import { blockedRecoveryForm, doneWhenEl, isLimit, openSessionBtn, reassignForm, sessLink, stopBtn, terminalBtn } from './inbox.js';
import { prettyJson } from './session.js';
import { statusPill } from './components.js';
import { STATUS } from './copy.js';
import { taskStatusKind } from './overview.js';
import { ap, loadAgent, m4Dialog, projectPage, requestProjectTab, selectProjectTab } from './views.js';
import { connectionSummary, loadConnections } from './connections.js';
import { canPreviewRef, latestAttempt, refPreviewControls } from './workflows.js';
import { clearComposer, clearComposerRefs, composeText, composerError, enhanceMessageInput, renderNewWorkRuntime, runtimeDestination, sendWithUndo, syncNewWorkComposer } from './composer.js';

import { criterionPanel, editCriteria, readCriteria } from './criteria.js';

export function renderWatches() {
  const watches = (desk().watches || []).filter((w) => w.status === 'active');
  reconcile($('#watches-list'), watches.length ? watches.map((w) => ({
    key: w.id, sig: sigOf(w), render: () => {
      const b = h('button', { type: 'button', class: 'btn btn-xs' }, 'Delete watch');
      b.addEventListener('click', () => automationAction(b, `watch:${w.id}`, () => api('DELETE', `/api/watches/${enc(w.id)}`)));
      return h('article', { class: 'feed-item' },
        h('button', { type: 'button', class: 'linkish', onclick: () => openTask(w.task_id) }, taskCode(w.task_id)),
        h('p', { class: 'mono' }, w.id), h('p', { class: 'hint' }, w.triggers.join(', '), ' · ', timeEl(w.created_at)), b);
    },
  })) : [{ key: 'empty', sig: 'empty', render: () => h('p', { class: 'muted' }, 'No active watches.') }]);
}

// ---------- working (conversations) ----------

export const STATE_RANK = { running: 0, needs_you: 1, idle: 2, stopped: 3 };

export function buildFamilies(sessions) {
  const byId = new Map(sessions.map((s) => [s.id, s]));
  const kids = new Map();
  for (const s of sessions) {
    if (s.parent_id && s.parent_id !== s.id && byId.has(s.parent_id)) {
      if (!kids.has(s.parent_id)) kids.set(s.parent_id, []);
      kids.get(s.parent_id).push(s);
    }
  }
  const when = (s) => toMs(s.activity_at || s.updated_at || s.created_at) || 0;
  const rankMemo = new Map();
  const rankOf = (s, seen = new Set()) => {
    if (rankMemo.has(s.id)) return rankMemo.get(s.id);
    if (seen.has(s.id)) return STATE_RANK[s.state] ?? 4;
    seen.add(s.id);
    const r = Math.min(STATE_RANK[s.state] ?? 4, ...(kids.get(s.id) || []).map((c) => rankOf(c, seen)));
    rankMemo.set(s.id, r);
    return r;
  };
  const cmp = (a, b) => (rankOf(a) - rankOf(b)) || (when(b) - when(a));
  const tree = (s, depth, seen) => {
    seen.add(s.id);
    const children = (kids.get(s.id) || []).filter((c) => !seen.has(c.id)).sort(cmp).map((c) => tree(c, depth + 1, seen));
    return { s, depth, rank: rankOf(s), kids: children };
  };
  const placed = new Set();
  const roots = sessions.filter((s) => !s.parent_id || s.parent_id === s.id || !byId.has(s.parent_id)).sort(cmp).map((s) => tree(s, 0, placed));
  // Sessions caught in a parent cycle still get shown.
  for (const s of sessions) if (!placed.has(s.id)) roots.push(tree(s, 0, placed));
  return roots;
}

export function flatten(fam, out = []) {
  out.push(fam.s);
  for (const k of fam.kids) flatten(k, out);
  return out;
}

export function finishedConversation(s) {
  if (s.state !== 'idle' || s.pending || s.draining || s.quarantine_reason || s.attention || isAssistantSession(s.id)) return false;
  const task = taskById(s.task_id);
  if (!task || !['done', 'cancelled'].includes(task.status)) return false;
  // A finished mission is one the server says was accepted; a cancelled one has no acceptance and stays as it was.
  if (task.status === 'done' ? task.acceptance?.accepted !== true : task.reviewed !== true) return false;
  if ((desk().standing_queues || []).some((lane) => lane.session_id === s.id)) return false;
  if (task.routine || (desk().routines || []).some((routine) => routine.session_id === s.id)) return false;
  return true;
}

export function renderAgents(project = '') {
  if (ui.tab === 'conversations' && route.view === 'missions') void conversationDirectory(project);
  else staleConversationDirectory();
  const all = desk().sessions || [];
  const sessions = project ? all.filter((s) => inProject(sessionProject(s), project)) : all;
  const where = project ? ` in ${wsName(project)}` : '';
  const fams = buildFamilies(sessions);
  const stopped = fams.filter((f) => flatten(f).every((s) => s.state === 'stopped' || finishedConversation(s)));
  const live = fams.filter((f) => !stopped.includes(f));
  const shown = ui.showStopped ? fams : live;
  const items = shown.map((f) => {
    const members = flatten(f);
    const ctx = members.map((s) => [taskById(s.task_id)?.code, wsName(s.workspace), ui.msgOpen.has(s.id), isAssistantSession(s.id)]);
    return { key: `fam:${f.s.id}`, sig: sigOf(members, ctx), render: () => familyEl(f) };
  });
  if (!sessions.length) {
    items.push({ key: 'empty', sig: `none${where}`, render: () => h('p', {class:'muted'}, `No active conversations${where}.`) });
  } else if (!shown.length) {
    items.push({ key: 'empty-live', sig: `idle${where}`, render: () => emptyEl('bot', `No agents working${where}.`, 'Give one a mission.', newWorkBtn()) });
  }
  reconcile($('#agents-list'), items);
  const active = sessions.filter((s) => s.state !== 'stopped' && !finishedConversation(s)).length;
  $('#agents-count').textContent = active ? String(active) : '';
  // Slots are shared by every project, so the note always counts them all.
  const running = all.filter((s) => s.state === 'running').length;
  const max = desk().settings?.max_agents;
  $('#agents-note').textContent = max ? `${running} of ${max} slots in use` : '';
  const more = $('#agents-more');
  if (setSig(more, sigOf(stopped.length, ui.showStopped))) {
    more.replaceChildren(stopped.length ? h('button', {
      type: 'button', class: 'linkish more-row',
      onclick: () => { ui.showStopped = !ui.showStopped; render(); },
    }, ui.showStopped ? 'Hide finished or stopped conversations' : `Show ${plural(stopped.length, 'finished or stopped conversation')}`) : '');
  }
}

export function newWorkBtn(label = 'New mission') {
  return h('button', { type: 'button', class: 'btn btn-sm', onclick: () => openNewWork() }, icon('plus'), label);
}

let directory;
// Leaving the history (another route or tab) makes the loaded first page stale; coming back re-reads it.
export function staleConversationDirectory() { if (directory) directory.stale = true; }

function paintConversationDirectory(box, page, project) {
  const retry = (more) => () => conversationDirectory(project, more, true, box);
  box.replaceChildren(h('h3', null, 'Conversation history'),
    ...page.rows.map((s) => h('a', {href:`#/session/${enc(s.id)}`}, `${s.name} · ${cap(s.state)}`)),
    page.rows.length || page.error ? '' : h('p', {class:'muted'}, 'No conversations in this project scope.'),
    page.next ? h('button', {class:'btn btn-sm', onclick:() => conversationDirectory(project,true,false,box)}, 'Load older conversations') : '',
    page.error ? h('p', {role:'alert'}, page.error.message, ' ', h('button', {class:'btn btn-sm',onclick:retry(page.error.more)}, 'Retry history')) : '');
}

export function renderProjectConversations(project) {
  return conversationDirectory(project, false, false, $('#project-conversation-directory'));
}

async function conversationDirectory(project, more = false, force = false, box = $('#conversation-directory')) {
  const key = JSON.stringify([auth.generation, project, box.id]);
  if (key !== directory?.key) {
    directory = {key, rows:[], next:null, loaded:false, loading:false, stale:false, known:null, error:null};
    box.replaceChildren();
  }
  const page = directory;
  const known = sigOf((desk().sessions || []).filter((s) => inProject(sessionProject(s), project)).map((s) => [s.id, s.state]));
  if (page.loading || (more && !page.next)) return;
  if (!more && page.loaded && !force && !page.stale && page.known === known) return;
  const q = new URLSearchParams();
  if (project) q.set('workspace', project);
  if (more) q.set('before', page.next);
  page.loading = true;
  page.stale = false;
  page.known = known;
  const valid = () => directory === page && auth.generation === JSON.parse(key)[0] &&
    (box.id === 'project-conversation-directory'
      ? route.view === 'project' && route.id === projectPage.id && projectPage.tab === 'conversations' && projectPage.detail?.project?.path === project
      : route.view === 'missions' && ui.tab === 'conversations' && activeProject() === project);
  try {
    const result = await api('GET', `/api/conversations?${q}`);
    if (!valid()) return;
    if (!Array.isArray(result.conversations)) throw new Error('Conversation history could not be read.');
    if (more) {
      const have = new Set(page.rows.map((s) => s.id));
      page.rows.push(...result.conversations.filter((s) => !have.has(s.id)));
    } else page.rows = result.conversations.slice();
    page.next = result.next;
    page.loaded = true;
    page.error = null;
  } catch (err) {
    if (valid()) {
      page.loaded = true;
      page.error = {message: err.message, more};
    }
  } finally {
    page.loading = false;
    if (directory === page && page.loaded && valid()) paintConversationDirectory(box, page, project);
  }
}

export function familyEl(f) {
  const el = h('div', { class: 'family' }, agentCard(f.s, f.depth));
  if (f.kids.length) el.appendChild(h('div', { class: 'family-children', role: 'group', 'aria-label': `Started by ${sessionTitle(f.s) || 'this agent'}` }, f.kids.map(familyEl)));
  return el;
}

export function plainPreview(text) {
  return String(text).replace(/^\s*#{1,6}\s+/gm, '').replace(/\*\*|__|`/g, '').replace(/\s+/g, ' ').trim();
}

export function activityText(s) {
  if (s.draining || s.quarantine_reason) return plainPreview(s.quarantine_reason || `Stopping: waiting for admitted ${personal().product} calls`);

  if (s.waiting === 'reply' && !['running', 'stopped'].includes(s.state)) return WAITING_TEXT.reply;
  if (s.activity) return plainPreview(plainProgress(s.activity));
  if (s.state === 'needs_you') return WAITING_TEXT[s.waiting] || 'Needs you';
  if (s.state === 'running') return 'Working…';
  if (s.state === 'stopped') return 'Stopped';
  return 'Idle';
}

export function agentMeta(s) {
  const bits = [];
  const agent = agentLabel(s);
  if (agent && !isAssistantSession(s.id)) bits.push(agentChip(s.agent_id, agent));
  const ws = wsName(sessionProject(s));
  if (ws) bits.push(h('span', { title: wsPath(sessionProject(s)) }, ws));
  bits.push(h('span', { class: ws ? 'dotsep' : null }, [toolLabel(s.tool) || TOOL_LABEL[s.tool] || cap(s.tool || 'agent'), ' · ', s.model || 'default model'].join('')));
  if (s.permissions && s.permissions !== 'guarded') {
    bits.push(h('span', { class: `chip ${s.permissions === 'autopilot' ? 'chip-warn' : 'chip-outline'}` }, PERM_LABEL[s.permissions] || s.permissions));
  }
  if (s.origin === 'wired') bits.push(h('span', { class: 'chip chip-outline', title: `Started by you outside ${personal().product}` }, 'wired'));

  if (s.schedule_id) {
    const sch = scheduleById(s.schedule_id);
    bits.push(h('span', { class: 'chip chip-outline', title: 'Started by a schedule' }, icon('calendar', 'ico-xs'), sch?.name || 'schedule'));
  }
  return bits;
}

export function agentCard(s, depth) {
  const id = s.id;
  const href = `#/session/${enc(id)}`;
  const task = taskById(s.task_id);
  const { code, name } = splitName(s, task);
  const wf = shownWorkflow(s.workflow);
  const card = h('article', { class: `card agent state-${s.state || 'idle'}${depth ? ' child' : ''}` });
  card.addEventListener('click', (e) => {
    if (e.target.closest('a, button, input, textarea, select, label, summary, form')) return;
    if (String(document.getSelection() || '')) return;
    location.hash = href;
  });
  const msgBtn = h('button', { type: 'button', class: 'btn btn-xs', 'aria-expanded': String(ui.msgOpen.has(id)), title: 'Message this agent' }, icon('message'), 'Message');
  msgBtn.addEventListener('click', (e) => {
    e.stopPropagation();
    if (ui.msgOpen.has(id)) ui.msgOpen.delete(id); else ui.msgOpen.add(id);
    render();
    focusVisible(`textarea[data-msg-for="${CSS.escape(id)}"]`);
  });
  card.appendChild(h('div', { class: 'agent-title' },
    code ? h('button', { type: 'button', class: 'linkish chip chip-code', title: 'Mission details', onclick: (e) => { e.stopPropagation(); openTask(task.id); } }, code) : null,
    isAssistantSession(id) ? h('span', { class: 'chip chip-assist', title: `Your assistant, ${assistantName()}` }, icon('sparkle', 'ico-xs')) : null,

    h('a', { class: 'agent-name', href, title: sessionTitle(s) }, name)));
  card.appendChild(h('div', { class: 'agent-meta' }, agentMeta(s)));
  card.appendChild(stateBadge(s));
  card.appendChild(h('div', { class: 'agent-activity' }, h('span', { class: 'act', title: s.activity || activityText(s) }, activityText(s)), timeEl(s.activity_at || s.updated_at)));
  card.appendChild(h('div', { class: 'agent-actions' },
    msgBtn,
    terminalBtn(id, 'btn btn-xs', [h('span', { class: 'hide-sm' }, 'Open terminal'), h('span', { class: 'show-sm' }, 'Terminal')]),
    s.state !== 'stopped' ? stopBtn(id, 'btn btn-xs', s.state === 'running' || !!s.draining || !!s.pending) : null));
  if (wf) card.appendChild(h('div', { class: 'agent-wf' }, miniTracker(wf)));
  if (ui.msgOpen.has(id)) card.appendChild(inlineMessage(s));
  return card;
}

export function inlineMessage(s) {
  const key = `msg:${s.id}`;
  const close = () => { ui.msgOpen.delete(s.id); document.activeElement?.blur(); render(); };
  const input = h('textarea', {
    rows: 2, 'data-msg-for': s.id, 'aria-label': `Message ${s.name || 'agent'}`,
    placeholder: 'Message for the next turn',
  });
  const send = h('button', { type: 'submit', class: 'btn btn-primary btn-sm' }, 'Send');
  const form = h('form', { class: 'agent-msg' }, input, send, h('button', { type: 'button', class: 'btn btn-ghost btn-sm', onclick: close }, 'Cancel'));
  form.addEventListener('click', (e) => e.stopPropagation());
  enhanceMessageInput(input, key);
  input.addEventListener('keydown', (e) => {
    if (e.defaultPrevented) return;
    if (e.key === 'Escape') { e.preventDefault(); close(); }
    if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); form.requestSubmit(); }
  });
  form.addEventListener('submit', (e) => {
    e.preventDefault();
    const text = composeText(input);
    if (!text) { input.focus(); return; }
    sendWithUndo(s.id, text, { input, onQueued: close });
  });
  return form;
}

// ---------- workflows (rendered generically) ----------

export const isWorkflow = (w) => !!w && typeof w === 'object' && Array.isArray(w.phases) && Array.isArray(w.steps);

// Accepts a bare workflow, {workflow, earlier} or the stored {current, items: {workflowId: workflow}}.
export function workflows(raw) {
  let w = raw;
  if (typeof w === 'string') { try { w = JSON.parse(w); } catch { return { current: null, all: [] }; } }
  if (!w || typeof w !== 'object') return { current: null, all: [] };
  const byRecent = (a, b) => (toMs(b.updatedAt) || 0) - (toMs(a.updatedAt) || 0);
  if (isWorkflow(w)) return { current: w, all: [w] };
  if ('workflow' in w) {
    const current = isWorkflow(w.workflow) ? w.workflow : null;
    const earlier = (Array.isArray(w.earlier) ? w.earlier : []).filter(isWorkflow).sort(byRecent);
    return { current, all: current ? [current, ...earlier] : earlier };
  }
  if (w.items && typeof w.items === 'object') {
    const all = (Array.isArray(w.items) ? w.items : Object.values(w.items)).filter(isWorkflow).sort(byRecent);
    const current = w.current != null && !Array.isArray(w.items) && isWorkflow(w.items[w.current]) ? w.items[w.current] : null;
    return { current, all };
  }
  return { current: null, all: [] };
}

export function shownWorkflow(raw) {
  const { current, all } = workflows(raw);
  return current || all[0] || null;
}

export const WF_STATE = {
  active: { label: 'Active', cls: 'badge-info' },
  blocked: { label: 'Blocked', cls: 'badge-needs' },
  complete: { label: 'Complete', cls: 'badge-done' },
  failed: { label: 'Failed', cls: 'badge-danger' },
  cancelled: { label: 'Cancelled', cls: 'badge-stopped' },
};
export const STEP_LABEL = { planned: 'Planned', working: 'Working', blocked: 'Blocked', done: 'Done', skipped: 'Skipped', failed: 'Failed', waiting: 'Waiting' };
export const STEP_ICON = { done: 'check', blocked: 'excl', skipped: 'minus', failed: 'x' };
export const ITEM_TONE = { planned: 'planned', working: 'working', waiting: 'waiting', done: 'done', failed: 'failed', dropped: 'skipped' };

export const currentStep = (wf) => (wf.currentStepId ? (wf.steps || []).find((s) => s.id === wf.currentStepId) : null);

export function stepTone(step, wf) {
  if (step.id === wf.currentStepId) {
    if (wf.state === 'failed') return 'failed';
    if (wf.state === 'blocked') return 'blocked';
    if (wf.state === 'cancelled') return 'skipped';
  }
  return STEP_LABEL[step.state] ? step.state : 'planned';
}

// One tracker segment per phase: its steps, or its items when the workflow reports items for that phase.
export function phaseProgress(wf) {
  return (wf.phases || []).map((ph) => {
    const steps = (wf.steps || []).filter((s) => s.phaseId === ph.id);
    const current = steps.some((s) => s.id === wf.currentStepId);
    const items = (wf.items || []).filter((it) => it.phaseId === ph.id && it.state !== 'dropped');
    if (items.length) {
      return { ph, unit: 'items', current, tones: items.map((it) => ITEM_TONE[it.state] || 'planned'), done: items.filter((i) => i.state === 'done').length, total: items.length };
    }
    return { ph, unit: 'steps', current, tones: steps.map((s) => stepTone(s, wf)), done: steps.filter((s) => s.state === 'done' || s.state === 'skipped').length, total: steps.length };
  });
}

export function tracker(wf, prog, full) {
  const cur = currentStep(wf);
  const label = `${wf.title || 'Progress'}: ${(WF_STATE[wf.state] || {}).label || wf.state}. ${prog.map((p) => `${p.ph.title} ${p.done} of ${p.total} ${p.unit}`).join(', ')}${cur ? `. Current step: ${cur.title}` : ''}`;
  return h('div', { class: full ? 'wf-track full' : 'wf-track', role: 'img', 'aria-label': label },
    prog.map((p) => h('div', {
      class: p.current ? 'wf-seg current' : 'wf-seg',
      title: `${p.ph.title}: ${p.done}/${p.total} ${p.unit} done`,
    },
    h('div', { class: 'wf-pips' }, p.tones.map((t) => h('i', { class: `pip ${t}` }))),
    full ? h('div', { class: 'wf-seg-label' }, h('span', { class: 't' }, p.ph.title), h('span', { class: 'n' }, `${p.done}/${p.total}`)) : null)));
}

export function miniTracker(wf) {
  const prog = phaseProgress(wf);
  const cur = currentStep(wf);
  const phase = cur ? (wf.phases || []).find((p) => p.id === cur.phaseId) : null;
  const done = (wf.steps || []).filter((s) => s.state === 'done' || s.state === 'skipped').length;
  const st = WF_STATE[wf.state] || { label: cap(wf.state || '') };
  const now = (wf.state === 'active' || wf.state === 'blocked') && cur
    ? [phase ? h('b', null, phase.title) : null, phase ? ' · ' : null, cur.title, wf.state === 'blocked' ? h('span', { class: 'chip chip-warn' }, 'Blocked') : null]
    : [h('b', null, st.label), ' · ', wf.title || ''];
  return h('div', { class: 'wf-mini', title: `${wf.title || 'Progress'}${wf.sourceSkill ? ` (${wf.sourceSkill})` : ''}` },
    tracker(wf, prog, false),
    h('div', { class: 'wf-now' }, icon('flow', 'ico-sm'), now, h('span', { class: 'faint' }, ` · ${done}/${(wf.steps || []).length}`)));
}

export function linkPill(kind, link) {
  if (!link || typeof link !== 'object') return null;
  const url = safeUrl(link.url);
  const kids = [icon(kind, 'ico-sm'), h('span', { class: 't' }, link.label || (kind === 'pr' ? 'Pull request' : 'Ticket')), link.state ? h('span', { class: 'st' }, link.state) : null];
  return url ? h('a', { class: 'wf-link', href: url, target: '_blank', rel: 'noopener noreferrer', title: url }, kids) : h('span', { class: 'wf-link' }, kids);
}

export function checksText(c) {
  const failed = Number(c.failed) || 0;
  const running = Number(c.running) || 0;
  return `Checks ${c.completed ?? 0}/${c.total ?? 0}${failed ? ` · ${failed} failed` : ''}${running ? ` · ${running} running` : ''}`;
}

export function checksPill(c, small) {
  if (!c || typeof c !== 'object') return null;
  const failed = Number(c.failed) || 0;
  const ok = !failed && c.total && c.completed === c.total && !Number(c.running);
  const cls = `wf-link${failed ? ' checks-fail' : ok ? ' checks-ok' : ''}`;
  const url = safeUrl(c.url);
  const kids = [icon(failed ? 'alert' : 'checks', 'ico-sm'), h('span', { class: 't' }, small ? `${c.completed ?? 0}/${c.total ?? 0}${failed ? ` · ${failed} failed` : ''}` : checksText(c))];
  return url ? h('a', { class: cls, href: url, target: '_blank', rel: 'noopener noreferrer', title: checksText(c) }, kids) : h('span', { class: cls, title: checksText(c) }, kids);
}

export function callout(tone, iconName, text) {
  return h('div', { class: `wf-callout ${tone}`, role: 'note' }, icon(iconName), h('div', { class: 'grow' }, md(text)));
}

export const REV_WORDS = { planned: 'Queued', working: 'Running', done: 'Done', failed: 'Failed', skipped: 'Skipped', waiting: 'Waiting' };

export function reviewerPill(r) {
  const state = REV_WORDS[r.state] ? r.state : 'planned';
  const words = r.result ? (state === 'done' ? r.result : `${REV_WORDS[state]}: ${r.result}`) : REV_WORDS[state];
  return h('span', { class: `rev st-${state}`, title: `${r.name}: ${words}` }, h('span', { class: 'd', 'aria-hidden': 'true' }), h('span', null, r.name), h('span', { class: 'r' }, `· ${words}`));
}

export function stepRow(step, wf) {
  const tone = stepTone(step, wf);
  const cur = step.id === wf.currentStepId;
  const li = h('li', { class: `step st-${tone}${cur ? ' current' : ''}`, 'aria-current': cur ? 'step' : null },
    h('span', { class: 'step-ico', title: STEP_LABEL[tone] }, STEP_ICON[tone] ? icon(STEP_ICON[tone]) : null),
    h('div', { class: 'step-title' }, step.title || step.id, h('span', { class: 'sr-only' }, ` (${STEP_LABEL[tone]}${cur ? ', current' : ''})`)));
  if (step.skill) li.appendChild(h('div', { class: 'step-sub' }, h('span', { class: 'chip chip-mono' }, step.skill)));
  if (step.detail) li.appendChild(h('div', { class: 'step-detail' }, step.detail));
  if (Array.isArray(step.reviewers) && step.reviewers.length) li.appendChild(h('div', { class: 'reviewers' }, step.reviewers.map(reviewerPill)));
  return li;
}

// Items laid out in dependency layers: each column depends only on earlier columns.
export function itemsRail(items) {
  const depth = new Map();
  for (const it of items) {
    const deps = (it.dependsOn || []).filter((d) => depth.has(d));
    depth.set(it.id, deps.length ? Math.max(...deps.map((d) => depth.get(d))) + 1 : 0);
  }
  const cols = [];
  for (const it of items) (cols[depth.get(it.id)] ||= []).push(it);
  const rail = h('div', { class: 'rail', role: 'list', 'aria-label': 'Items' });
  cols.forEach((col, i) => {
    if (i) rail.appendChild(h('div', { class: 'rail-arrow', 'aria-hidden': 'true' }, icon('arrowDown')));
    rail.appendChild(h('div', { class: 'rail-col' }, col.map(itemNode)));
  });
  return rail;
}

export function itemNode(it) {
  const prUrl = it.pullRequest && safeUrl(it.pullRequest.url);
  const links = [];
  if (prUrl) links.push(extLink(prUrl, it.pullRequest.label || 'Pull request'));
  else if (it.pullRequest?.label) links.push(h('span', null, it.pullRequest.label));
  if (it.checks) links.push(checksPill(it.checks, true));
  if (it.sessionId) links.push(h('a', { href: `#/session/${enc(it.sessionId)}` }, sessionName(it.sessionId) ? 'Agent' : 'Session'));
  return h('div', { class: `item st-${it.state || 'planned'}`, role: 'listitem' },
    h('div', { class: 'item-top' },
      h('span', { class: 'item-id' }, it.id),
      it.kind ? h('span', { class: 'faint' }, it.kind.replace(/-/g, ' ')) : null,
      h('span', { class: 'item-state' }, it.state || 'planned')),
    h('div', { class: 'item-title' }, it.title || ''),
    it.dependsOn?.length ? h('div', { class: 'item-deps', title: `Depends on ${it.dependsOn.join(', ')}` }, 'after ', it.dependsOn.join(', ')) : null,
    it.detail ? h('div', { class: 'item-detail' }, it.detail) : null,
    links.length ? h('div', { class: 'item-links' }, links) : null);
}

export function progressLinks(wf) {
  return [linkPill('ticket', wf.ticket), linkPill('pr', wf.pullRequest), checksPill(wf.checks),
    wf.branch ? h('span', { class: 'wf-link', title: `Branch ${wf.branch}` }, icon('branch', 'ico-sm'), h('span', { class: 't mono' }, wf.branch)) : null].filter(Boolean);
}

export function workflowCard(wf, keyPrefix, nested, includeLinks = true) {
  const st = WF_STATE[wf.state] || { label: cap(wf.state || 'unknown'), cls: '' };
  const prog = phaseProgress(wf);
  const steps = wf.steps || [];
  const card = h('section', { class: nested ? 'wf-card' : 'card wf-card', 'aria-label': `Progress: ${wf.title || ''}` });
  card.appendChild(h('div', { class: 'wf-head' },
    h('span', { class: 'wf-ico', 'aria-hidden': 'true' }, icon('flow')),
    h('div', { class: 'grow' },
      h('div', { class: 'wf-title' }, wf.title || 'Progress'),
      h('div', { class: 'wf-sub' },
        wf.sourceSkill ? h('span', { class: 'chip chip-mono', title: 'Skill' }, wf.sourceSkill) : null,
        wf.revision != null ? h('span', null, `rev ${wf.revision}`) : null,
        wf.updatedAt ? h('span', null, 'updated ', timeEl(wf.updatedAt)) : null)),
    h('span', { class: `badge ${st.cls}` }, st.label)));
  const links = includeLinks ? progressLinks(wf) : [];
  if (links.length) card.appendChild(h('div', { class: 'wf-links' }, links));
  if (prog.length) card.appendChild(tracker(wf, prog, true));
  if (wf.reason && wf.state !== 'complete') card.appendChild(callout(wf.state === 'failed' ? 'danger' : '', 'alert', wf.reason));
  if (wf.outcome) card.appendChild(callout('ok', 'check', wf.outcome));
  const items = Array.isArray(wf.items) ? wf.items : [];
  if (items.length) {
    card.appendChild(h('div', { class: 'wf-section-label' }, 'Items', h('span', { class: 'n' }, `${items.filter((i) => i.state === 'done').length}/${items.filter((i) => i.state !== 'dropped').length} done`)));
    card.appendChild(itemsRail(items));
  }
  card.appendChild(h('div', { class: 'wf-section-label' }, 'Steps', h('span', { class: 'n' }, `${steps.filter((s) => s.state === 'done' || s.state === 'skipped').length}/${steps.length}`)));
  // Phones open only the current phase; wider screens open every unfinished phase.
  const narrow = window.matchMedia('(max-width: 640px)').matches;
  for (const p of prog) {
    const phaseSteps = steps.filter((s) => s.phaseId === p.ph.id);
    const finished = phaseSteps.every((s) => s.state === 'done' || s.state === 'skipped');
    const doneSteps = phaseSteps.filter((s) => s.state === 'done' || s.state === 'skipped').length;
    card.appendChild(details(`${keyPrefix}:ph:${p.ph.id}`, p.current || (!narrow && !finished), p.current ? 'phase current' : 'phase',
      [icon('chevR', 'ico-sm chev'), p.ph.title, h('span', { class: 'n' }, `${doneSteps}/${phaseSteps.length}`)],
      h('ol', { class: 'steps' }, phaseSteps.map((s) => stepRow(s, wf)))));
  }
  const orphans = steps.filter((s) => !(wf.phases || []).some((p) => p.id === s.phaseId));
  if (orphans.length) card.appendChild(h('ol', { class: 'steps' }, orphans.map((s) => stepRow(s, wf))));
  if (Array.isArray(wf.skillsUsed) && wf.skillsUsed.length) {
    card.appendChild(h('div', { class: 'skills' }, 'Skills used', wf.skillsUsed.map((x) => h('span', { class: 'chip chip-mono' }, x))));
  }
  return card;
}

// ---------- missions board ----------

export const WORK_COLS = [
  { id: 'ready', title: 'Ready', empty: 'Nothing queued.' },
  { id: 'working', title: 'Working', empty: 'No one is working a mission.' },
  { id: 'needs', title: 'Needs you', empty: 'Nothing needs you.' },
  { id: 'blocked', title: 'Blocked', empty: 'Nothing blocked.' },
  { id: 'done', title: 'Done', empty: 'Nothing finished yet.' },
];
export const DONE_LIMIT = 6;

// Only explicitly identified reviewed-recipe attempts collapse into a run.
export function missionRows(tasks) {
  const rows = new Map();
  for (const t of tasks || []) {
    const mission = t.reviewed_mission;
    const key = mission?.run_id ? `run:${mission.run_id}` : `task:${t.id}`;
    if (!rows.has(key)) rows.set(key, mission?.run_id ? { ...mission, workspace: t.workspace } : t);
  }
  return [...rows.values()];
}

export const fixedReviewTeam = (task) => !!task?.reviewed_mission?.fixed_team;

// Accepted and reopened come only from the server's `acceptance` projection (task_json.acceptance, one rule
// in the store). Nothing in the UI decides what they mean; these only word what the server says.
export const acceptedNow = (t) => t?.acceptance?.accepted === true;
export const reopenedNow = (t) => !acceptedNow(t) && t?.acceptance?.reopened === true;
const outcomeLine = (o) => firstLine(o?.outcome || o?.result || '');
export function acceptanceNote(t) {
  const a = t?.acceptance;
  if (acceptedNow(t)) {
    const line = outcomeLine(a.accepted_outcome);
    return h('p', { 'data-acceptance': 'accepted' }, h('strong', null, 'Accepted'), a.accepted_by ? ` by ${a.accepted_by}` : '',
      a.accepted_at ? [' · ', timeEl(a.accepted_at)] : null, line ? [': ', line] : null);
  }
  if (reopenedNow(t)) {
    const line = outcomeLine(a.earlier_accepted_outcome);
    return h('p', { 'data-acceptance': 'reopened' }, h('strong', null, 'Reopened.'), ' An earlier outcome was accepted and stays on record', line ? [': ', line] : '.');
  }
  return null;
}

// Reopening is the one way back from an accepted item. The accepted outcome stays on record; the next outcome
// needs its own acceptance. A reopened item loses any local "Accepted." receipt its earlier review cards kept.
export async function reopenItem(t, btn, ok, after, text) {
  const direction = (text || '').trim();
  const body = direction ? { action: 'reopen', text: direction } : { action: 'reopen' };
  const res = await act(btn, () => api('POST', `/api/tasks/${enc(t.id)}/action`, body), ok);
  if (res) {
    for (const k of [...ui.done.keys()]) if (String(k).startsWith(`review:${t.id}:`)) ui.done.delete(k);
    setDraft(`reopen:${t.id}:text`, '');
    reopenOpen.delete(t.id);
    after?.();
  }
  return res;
}

// Which accepted items have their reopen step showing, so a poll re-render keeps it (and its draft) open.
const reopenOpen = new Set();

// An accepted item asks for a second step: reopening it is deliberate and visible. The step is a clear
// "Reopen and start" with an optional note on what needs to change, which the next attempt is given.
export function reopenControl(t, ok, after) {
  if (!acceptedNow(t)) {
    const b = h('button', { type: 'button', class: 'btn btn-sm', 'data-act': 'reopen' }, icon('resume'), 'Reopen');
    b.addEventListener('click', () => reopenItem(t, b, ok, after));
    return b;
  }
  const dk = `reopen:${t.id}:text`;
  const toggle = h('button', {
    type: 'button', class: 'btn btn-sm', 'data-act': 'reopen',
    title: 'Reopen this accepted item. Its accepted outcome stays on record, and the next outcome needs its own acceptance.',
  }, icon('resume'), 'Reopen…');
  const field = h('textarea', {
    name: 'reopen-text', rows: 3, value: getDraft(dk) || '', 'data-reopen': 'text',
    placeholder: 'Optional. It is given to the next attempt along with the original brief and the accepted result.',
  });
  field.addEventListener('input', () => setDraft(dk, field.value));
  const go = h('button', { type: 'submit', class: 'btn btn-sm btn-primary', 'data-act': 'reopen-start' }, icon('resume'), 'Reopen and start');
  const cancel = h('button', { type: 'button', class: 'btn btn-sm', 'data-act': 'reopen-cancel' }, 'Cancel');
  const panel = h('form', { class: 'inline-form', 'data-reopen': 'panel', hidden: !reopenOpen.has(t.id) },
    h('label', { class: 'field' }, h('span', null, 'What needs to change?'), field),
    h('div', { class: 'form-actions' }, go, cancel));
  const show = (on) => {
    if (on) reopenOpen.add(t.id); else reopenOpen.delete(t.id);
    panel.hidden = !on;
    toggle.hidden = on;
    if (on) field.focus();
  };
  toggle.hidden = reopenOpen.has(t.id);
  toggle.addEventListener('click', () => show(true));
  cancel.addEventListener('click', () => { setDraft(dk, ''); field.value = ''; show(false); });
  panel.addEventListener('submit', (e) => { e.preventDefault(); reopenItem(t, go, ok, after, field.value); });
  return h('div', { class: 'reopen-control', 'data-reopen': 'control' }, toggle, panel);
}
export const reviewedRunLink = (run) => `#/workflow-run/${enc(run.run_id)}`;
export const reviewedLead = (run) => agentById(run.lead)?.name || run.lead;
export function reviewedStage(run) {
  if (run.status === 'completed') return 'Approved';
  if (run.status === 'cancelled') return 'Cancelled';
  if (run.stage === 'decision') return 'Your decision';
  if (run.stage === 'review') return `Review by ${agentById(run.reviewer)?.name || run.reviewer}`;
  return 'Lead stage';
}

// One board status per mission, derived from its state and what it needs now; nothing is stored.
export function boardStatus(t) {
  if (t.run_id) {
    if (['completed', 'cancelled'].includes(t.status)) return 'done';
    if (['gate', 'awaiting_human'].includes(t.status)) return 'needs';
    if (['blocked', 'paused', 'failed'].includes(t.status)) return 'blocked';
    if (t.status === 'pending') return 'ready';
    const current = taskById(t.current_task_id);
    const col = current && boardStatus(current);
    return ['ready', 'needs', 'blocked'].includes(col) ? col : 'working';
  }
  if (t.status === 'cancelled') return 'done';
  const asked = (desk().needs_you || []).some((n) => String(n.task_id) === String(t.id) && !isLimit(n));
  if (asked || (t.status === 'active' && sessionById(t.owner_session)?.state === 'needs_you')) return 'needs';
  if (t.status === 'done') return 'done';
  if (t.status === 'active') return 'working';
  if (t.status === 'blocked' || (!t.ready && Array.isArray(t.waiting_on) && t.waiting_on.length)) return 'blocked';
  return 'ready';
}

// Determinate only from the owner session's own reported workflow steps (the agent-progress alias);
// another workflow run's steps, an earlier report, or a session now on another mission are not this
// mission's progress. No applicable current report means indeterminate.
export function missionReport(t) {
  const own = sessionById(t.owner_session);
  if (!own) return null;
  const mine = own.task_id != null ? String(own.task_id) === String(t.id) : String(own.name || '').startsWith(`${t.code || `T-${t.id}`} `);
  if (!mine) return null;
  return workflows(own.workflow).current;
}

export function missionProgress(t) {
  // An accepted item is not progressing; a reopened one does not inherit its earlier attempt's finished steps.
  if (acceptedNow(t)) return null;
  const steps = missionReport(t)?.steps || [];
  if (!steps.length) return null;
  const done = steps.filter((s) => s.state === 'done' || s.state === 'skipped').length;
  if (reopenedNow(t) && done === steps.length) return null;
  return { done, total: steps.length };
}

// Backend priorities are p0 (urgent) to p3 (low), p2 by default: only above-normal ones get a chip.
export const PRI_RANK = { p0: 0, p1: 1, p2: 2, p3: 3 };
export const priRank = (p) => (typeof p === 'number' ? p : PRI_RANK[String(p || '').toLowerCase()] ?? 2);

export function priLabel(p) {
  const r = priRank(p);
  if (r >= 2) return null;
  return h('span', { class: `chip ${r === 0 ? 'chip-danger' : 'chip-warn'}`, title: 'Priority' }, `P${r}`);
}

export function taskFoot(t, col) {
  // A mission that names no agent runs as the default agent when it starts.
  const agent = isHumanTask(t) ? `Assigned to ${humanAssignee(t)}`
    : agentLabel(t) || agentLabel(sessionById(t.owner_session)) || (isQueued(t) ? 'Default agent' : '');
  const foot = (cls, ...kids) => h('div', { class: `tchip-foot${cls ? ` ${cls}` : ''}` }, agent ? [h('span', { class: 'tchip-agent' }, agent), ' · '] : null,
    reopenedNow(t) ? [h('span', { class: 'tchip-reopened', 'data-acceptance': 'reopened' }, 'Reopened · earlier outcome kept'), ' · '] : null, kids);
  if (col === 'ready') {
    if (t.ready) return foot('', t.auto ? 'Queued · starts soon' : 'Planned');
    if (Array.isArray(t.waiting_on) && t.waiting_on.length) return foot('', `waits on ${t.waiting_on.map(taskCode).join(', ')}`);
    if (t.handoff) return foot('', 'Handed off · waiting for the next owner');
    return foot('', 'Open');
  }
  if (col === 'working') {
    const code = t.code || `T-${t.id}`;
    const own = sessionById(t.owner_session);
    let who = t.owner_name || own?.name || 'Working';
    if (own && (String(own.task_id) === String(t.id) || String(own.name || '').startsWith(`${code} `))) who = own.waiting === 'reply' ? 'Waiting for reply' : STATE_WORD[own.state] || 'Working';
    else if (own && own.task_id != null) who = `in ${taskCode(own.task_id)}`;
    const detail = own?.draining || own?.quarantine_reason ? activityText(own) : t.note ? firstLine(t.note) : plainProgress(own?.activity || '');
    return foot(own?.state === 'needs_you' ? 'warn' : 'run', who, detail ? ` · ${detail}` : '');
  }
  if (col === 'needs') {
    const owner = sessionById(t.owner_session);
    return foot('warn', h('a', {href:'#/inbox'}, 'Needs you in the Inbox'),
      owner?.draining || owner?.quarantine_reason ? ` · ${activityText(owner)}` : '');
  }
  if (col === 'blocked') return foot('warn', firstLine(t.note) || (Array.isArray(t.waiting_on) && t.waiting_on.length ? `waits on ${t.waiting_on.map(taskCode).join(', ')}` : 'Blocked'));
  if (t.status === 'cancelled') return foot('', 'Cancelled');
  if (acceptedNow(t)) {
    const line = outcomeLine(t.acceptance.accepted_outcome);
    return foot('', h('span', { 'data-acceptance': 'accepted' }, 'Accepted'), line ? ` · ${line}` : '');
  }
  return foot('', t.status === 'done' ? `Finished, not accepted yet${firstLine(t.result) ? ` · ${firstLine(t.result)}` : ''}` : firstLine(t.result) || 'Done');
}

export const STATE_WORD = { running: 'Running', idle: 'Idle', needs_you: 'Needs you', stopped: 'Stopped' };

export function progressBar(t, code) {
  const p = missionProgress(t);
  if (!p) return h('progress', { class: 'mprogress', 'aria-label': `${code} is working`, 'aria-valuetext': 'Working, progress not reported' });
  const pct = Math.round((100 * p.done) / p.total);
  return h('progress', { class: 'mprogress', max: 100, value: pct, 'aria-label': `${code} progress`, 'aria-valuenow': pct, 'aria-valuetext': `${p.done} of ${p.total} steps done` });
}

export function taskChip(t, col) {
  const avatar = () => h('span', { class: 'mission-card-icon handoff-icon handoff-lead-icon' }, icon(t.run_id ? 'checks' : 'task'));
  if (t.run_id) {
    const href = reviewedRunLink(t);
    const card = h('div', { class: 'tchip reviewed-mission', 'data-reviewed-run': t.run_id },
      avatar(),
      h('div', { class: 'tchip-top' },
        h('span', { class: 'tchip-code' }, 'Independent review'),
        h('span', { class: `tchip-status st-${col}`, 'data-board-status': col }, WORK_COLS.find((c) => c.id === col)?.title || col)),
      h('a', { class: 'tchip-open', href }, h('span', { class: 'tchip-title' }, t.title || 'Untitled mission')),
      doneWhenEl(t.done_when, 'tchip-done'),
      h('div', { class: 'tchip-foot' }, h('span', { class: 'tchip-agent' }, `Lead: ${reviewedLead(t)}`), ' · ', reviewedStage(t)));
    card.addEventListener('click', (e) => {
      if (e.target.closest('button, a') || String(document.getSelection() || '')) return;
      location.hash = href;
    });
    return card;
  }
  const code = t.code || `T-${t.id}`;
  const agent = agentLabel(t) || agentLabel(sessionById(t.owner_session));
  const editable = isQueued(t) && !isHumanTask(t);
  // A card, not a button, so a queued mission can carry its own Edit button; the title opens the details.
  const card = h('div', { class: `tchip ${t.status || ''}` },
    avatar(),
    h('div', { class: 'tchip-top' },
      h('span', { class: 'tchip-code' }, code),
      priLabel(t.priority),
      t.parent_id != null ? h('span', null, `in ${taskCode(t.parent_id)}`) : null,
      Array.isArray(t.subtasks) && t.subtasks.length ? h('span', null, plural(t.subtasks.length, 'sub-mission')) : null,
      isHumanTask(t) && humanTaskOpen(t) ? h('span', { class: 'tag chip chip-outline', title: 'Owned by a person, not an agent' }, 'your task')
        : !t.auto && t.status === 'open' ? h('span', { class: 'tag chip chip-outline', title: 'Added to the board without starting' }, 'manual') : null,
      h('span', { class: `tchip-status st-${col}`, 'data-board-status': col }, WORK_COLS.find((c) => c.id === col)?.title || col),
      editable ? h('button', { type: 'button', class: 'tchip-edit', title: `Edit ${code} before an agent takes it`, 'aria-label': `Edit ${code}`, onclick: () => openEditMission(t.id) }, icon('edit', 'ico-xs'), 'Edit') : null),
    h('button', { type: 'button', class: 'tchip-open', 'aria-label': `${code}: ${t.title || ''}${agent ? `, ${agent}` : ''}`, onclick: () => openTask(t.id) },
      h('span', { class: 'tchip-title' }, t.title || firstLine(t.brief) || 'Untitled mission')),
    doneWhenEl(t.done_when, 'tchip-done'),
    taskFoot(t, col),
    col === 'working' ? progressBar(t, code) : null);
  card.addEventListener('click', (e) => {
    if (e.target.closest('button, a') || String(document.getSelection() || '')) return;
    openTask(t.id);
  });
  return card;
}

export function renderWork(project = '') {
  const board = $('#work-board');
  if (!board.dataset.built) {
    board.dataset.built = '1';
    board.replaceChildren(...WORK_COLS.map((c) => h('section', { class: `wcol wcol-${c.id}`, 'aria-label': c.title },
      h('div', { class: 'wcol-head' }, h('span', { class: 'dot', 'aria-hidden': 'true' }), c.title, h('span', { class: 'count-pill', id: `wc-${c.id}` })),
      h('div', { class: 'wlist', id: `wl-${c.id}` }),
      h('div', { id: `wm-${c.id}` }))));
  }
  const tasks = missionRows((desk().tasks || []).filter((t) => inProject(t.workspace, project)));
  const groups = { ready: [], working: [], needs: [], blocked: [], done: [] };
  for (const t of tasks) groups[boardStatus(t)].push(t);
  const updated = (t) => toMs(t.updated_at) || 0;
  groups.ready.sort((a, b) => (Number(!!b.ready) - Number(!!a.ready)) || (priRank(a.priority) - priRank(b.priority)) || (Number(a.id || 0) - Number(b.id || 0)));
  for (const k of ['working', 'needs', 'blocked', 'done']) groups[k].sort((a, b) => updated(b) - updated(a));
  for (const c of WORK_COLS) {
    let list = groups[c.id];
    let hidden = 0;
    if (c.id === 'done' && !ui.showAllDone && list.length > DONE_LIMIT) { hidden = list.length - DONE_LIMIT; list = list.slice(0, DONE_LIMIT); }
    $(`#wc-${c.id}`).textContent = String(groups[c.id].length);
    const items = list.map((t) => ({
      key: t.run_id ? `run:${t.run_id}` : `t:${t.id}`,
      sig: t.run_id ? sigOf(t, c.id, reviewedLead(t), reviewedStage(t)) : sigOf(t, c.id, missionProgress(t), (t.waiting_on || []).map(taskCode), taskCode(t.parent_id), ['name', 'state', 'waiting', 'activity', 'draining', 'quarantine_reason', 'task_id'].map((k) => sessionById(t.owner_session)?.[k])),
      render: () => taskChip(t, c.id),
    }));
    if (!items.length) items.push({ key: 'empty', sig: c.empty, render: () => h('div', { class: 'wempty' }, c.empty) });
    reconcile($(`#wl-${c.id}`), items);
    const more = $(`#wm-${c.id}`);
    if (c.id === 'done' && setSig(more, sigOf(hidden, ui.showAllDone, groups.done.length))) {
      more.replaceChildren(hidden || (ui.showAllDone && groups.done.length > DONE_LIMIT)
        ? h('button', { type: 'button', class: 'linkish wmore', onclick: () => { ui.showAllDone = !ui.showAllDone; render(); } }, ui.showAllDone ? 'Show fewer' : `Show ${hidden} more`)
        : '');
    }
  }
  const open = groups.ready.length + groups.working.length + groups.needs.length + groups.blocked.length;
  board.classList.toggle('has-missions', tasks.length > 0);
  board.classList.toggle('empty-missions', !tasks.length);
  let empty = $('#missions-empty');
  if (!empty) {
    empty = h('div', { id: 'missions-empty', class: 'card board-empty', hidden: true },
      h('span', { class: 'handoff-icon handoff-assistant-icon' }, icon('board')),
      h('h3', null, 'No missions here yet'),
      h('p', null, 'Write a brief to give the team an outcome.'),
      h('button', { type: 'button', class: 'btn btn-primary', onclick: () => openNewWork() }, icon('plus'), 'New mission'));
    board.after(empty);
  }
  empty.hidden = tasks.length > 0;
  $('#work-count').textContent = `${open} open`;
}

// ---------- tabs ----------

export const TABS = ['board', 'conversations'];

// Roving-tabindex tablist: click selects, arrows/Home/End move and select.
export function wireTablist(list, tabs, current, select) {
  list.addEventListener('click', (e) => {
    const b = e.target.closest('[role="tab"]');
    if (b) select(b.dataset.tab, false);
  });
  list.addEventListener('keydown', (e) => {
    const i = Math.max(0, tabs.indexOf(current()));
    let next = null;
    if (e.key === 'ArrowRight') next = tabs[(i + 1) % tabs.length];
    else if (e.key === 'ArrowLeft') next = tabs[(i + tabs.length - 1) % tabs.length];
    else if (e.key === 'Home') next = tabs[0];
    else if (e.key === 'End') next = tabs[tabs.length - 1];
    if (next) { e.preventDefault(); select(next, true); }
  });
}

export function paintTabs(list, panelPrefix, tabs, tab, focus) {
  for (const b of $$('[role="tab"]', list)) {
    const on = b.dataset.tab === tab;
    b.setAttribute('aria-selected', String(on));
    b.tabIndex = on ? 0 : -1;
    if (on && focus) b.focus();
  }
  for (const p of tabs) $(`#${panelPrefix}-${p}`).hidden = p !== tab;
}

export function selectTab(tab, focus) {
  if (!TABS.includes(tab)) tab = 'board';
  ui.tab = tab;
  ls.set(K.tab, tab);
  paintTabs($('#missions-tabs'), 'mpanel', TABS, tab, focus);
  if (route.view === 'missions') renderEarlierConversations();
  if (tab === 'conversations' && route.view === 'missions') void conversationDirectory(activeProject());
  else staleConversationDirectory();
}

export function setupTabs() {
  wireTablist($('#missions-tabs'), TABS, () => ui.tab, selectTab);
  selectTab(ui.tab, false);
}

export function fromLabel(from) {
  if (from == null || from === '' || from === 'operator' || from === 'you') return 'You';
  if (typeof from === 'object') return from.name || from.id || 'Someone';
  return sessionName(from) || String(from);
}

export const isDirectMail = (m) => m.to_task != null || !!m.to_session || !!(m.to && m.to !== 'all');

export function mailItem(m) {
  const fromId = m.from_session ?? (typeof m.from === 'object' && m.from ? m.from.id : null);
  const from = typeof m.from === 'string' && m.from ? m.from : fromLabel(m.from);
  const who = fromId
    ? h('a', { class: 'who', href: `#/session/${enc(fromId)}` }, from)
    : h('span', { class: 'who' }, from);
  const direct = isDirectMail(m);
  const to = m.to || (m.to_task != null ? `T-${m.to_task}` : sessionName(m.to_session) || 'Conversation');
  const recipient = !direct ? null : m.to_task != null
    ? h('button', { type: 'button', class: 'linkish mail-recipient', onclick: () => openTask(m.to_task) }, to)
    : m.to_session ? h('a', { class: 'mail-recipient', href: `#/session/${enc(m.to_session)}` }, to)
      : h('span', { class: 'mail-recipient' }, to);
  return h('article', { class: 'feed-item' },
    h('div', { class: 'feed-top' }, icon(fromId ? 'bot' : 'user', 'ico-sm'), who, recipient ? ['to', recipient] : null,
      m.workspace ? h('span', { class: 'chip chip-outline mail-project', title: wsPath(m.workspace) }, wsName(m.workspace)) : null, timeEl(m.at)),
    m.subject ? h('div', { class: 'feed-title' }, m.subject) : null,
    m.body ? h('div', { class: 'feed-body' }, expandable(md(m.body), `mail:${m.id}`, isLong(m.body, 6, 480))) : null);
}

export function sortedMail(messages, chronological = false) {
  return messages.filter((m) => !chronological || isDirectMail(m)).sort((a, b) => {
    const order = (Number(a.id) - Number(b.id)) || ((toMs(a.at) || 0) - (toMs(b.at) || 0));
    return chronological ? order : -order;
  });
}

export function renderMailFeed(container, messages, empty, chronological = false) {
  const items = sortedMail(messages, chronological).map((m) => ({ key: `m:${m.id}`, sig: sigOf(m), render: () => mailItem(m) }));
  if (!items.length) items.push({ key: 'empty', sig: empty, render: () => h('p', { class: 'empty empty-sm' }, empty) });
  reconcile(container, items);
}

export function renderBoard() {
  const mail = (desk().board || []).filter((m) => !m.workspace).sort((a, b) => ((toMs(b.at) || 0) - (toMs(a.at) || 0)) || (Number(b.id) - Number(a.id)));
  $('#posts-count').textContent = mail.length ? String(mail.length) : '';
  const items = mail.map((m) => ({ key: `m:${m.id}`, sig: sigOf(m, sessionName(m.from)), render: () => mailItem(m) }));
  if (!items.length) items.push({ key: 'empty', sig: 'e', render: () => h('div', { class: 'empty empty-sm' }, 'No posts without a project.') });
  reconcile($('#board-list'), items);
}

export function renderEarlierConversations() {
  const section = $('#earlier-conversations');
  section.hidden = ui.tab !== 'conversations' || !!activeProject();
  if (section.hidden) return;
  $('#h-earlier').textContent = `Earlier conversations with ${assistantName()}`;
  void earlierLinks($('#earlier-list'));
}

export async function earlierLinks(box, before = null) {
  const generation = auth.generation, current = assistantSessionId();
  const identity = JSON.stringify([generation,current]);
  if (before == null && box.dataset.identity === identity) return;
  if (before == null) box.replaceChildren();
  box.dataset.identity = identity;
  const valid = () => box.isConnected && generation === auth.generation && current === assistantSessionId();
  try {
    const page = await api('GET', `/api/assistant/history${before == null ? '' : `?before=${enc(before)}`}`);
    if (!valid()) return;
    if (!Array.isArray(page.history)) throw new Error('Earlier conversations could not be read.');
    const seen = new Set([...box.querySelectorAll('a')].map(a => a.dataset.id));
    for (const e of page.history) {
      if (!e.session_id || e.session_id === current || seen.has(e.session_id)) continue;
      seen.add(e.session_id);
      box.append(h('a', {class:'btn btn-sm earlier-link',dataset:{id:e.session_id},href:`#/session/${enc(e.session_id)}`}, 'Conversation from ', timeEl(e.created_at)));
    }
    if (!seen.size) box.append(h('p', {class:'hint'}, 'No earlier conversations.'));
    if (page.next != null) box.append(h('button', {class:'btn btn-sm',onclick:e => { e.currentTarget.remove(); void earlierLinks(box,page.next); }}, 'Load older conversations'));
  } catch (error) {
    if (!valid()) return;
    const retry = h('p', {role:'alert'}, error.message, ' ', h('button', {class:'btn btn-sm',onclick:() => {
      retry.remove(); delete box.dataset.identity; void earlierLinks(box,before);
    }}, 'Retry history'));
    box.append(retry);
  }
}

export function everyText(min) {
  const n = Number(min);
  if (!n) return 'manually';
  if (n % 1440 === 0) return n === 1440 ? 'every day' : `every ${n / 1440} days`;
  if (n >= 60 && n % 60 === 0) return n === 60 ? 'every hour' : `every ${n / 60} h`;
  return `every ${n} min`;
}

export function scheduleItem(s) {
  const toggle = h('input', { type: 'checkbox', role: 'switch', checked: !!s.enabled, 'aria-label': `Enabled: ${s.name || 'schedule'}` });
  toggle.addEventListener('change', async () => {
    const want = toggle.checked;
    const res = await act(null, () => api('POST', `/api/schedules/${enc(s.id)}`, { enabled: want }), want ? 'Schedule enabled' : 'Schedule paused');
    if (!res) toggle.checked = !want;
  });
  const del = confirmBtn({
    key: `del:${s.id}`, cls: 'btn btn-xs btn-ghost btn-danger', label: '', armedLabel: 'Delete?', iconName: 'trash', title: 'Delete schedule',
    run: (b) => act(b, () => api('DELETE', `/api/schedules/${enc(s.id)}`), 'Schedule deleted'),
  });
  del.setAttribute('aria-label', `Delete ${s.name || 'schedule'}`);
  const meta = [h('span', null, everyText(s.every_minutes))];
  if (!s.enabled) meta.push(h('span', null, 'paused'));
  else if (s.next_run_at) meta.push(h('span', null, 'next ', timeEl(s.next_run_at)));
  if (s.last_run_at) meta.push(h('span', null, 'last ', timeEl(s.last_run_at)));
  if (Number(s.failures)) meta.push(h('span', { class: 'chip chip-danger' }, plural(Number(s.failures), 'failure')));
  if (s.workspace) meta.push(h('span', { title: wsPath(s.workspace) }, wsName(s.workspace)));
  if (Array.isArray(s.connection_ids) && s.connection_ids.length) {
    void loadConnections(null);
    meta.push(h('span', null, 'GitHub: ', s.connection_ids.map(connectionSummary).join(', ')));
  }
  if (s.session_id) meta.push(h('a', { href: `#/session/${enc(s.session_id)}` }, 'Last conversation'));
  return h('article', { class: `feed-item sched${s.enabled ? '' : ' off'}` },
    h('div', { class: 'sched-name', title: s.name }, s.name || s.id),
    h('div', { class: 'sched-side' }, h('label', { class: 'switch' }, toggle, h('span', { 'aria-hidden': 'true' })), del),
    h('div', { class: 'sched-meta' }, meta),
    s.blocked_reason ? h('p', { class: 'hint hint-warn' }, s.blocked_reason, ' ',
      h('a', { href: '#/settings/models' }, 'Open model settings'), ', then enable this schedule again.') : null,
    s.prompt ? details(`sched:${s.id}`, false, 'sched-prompt', `Prompt${s.fresh_conversation === false ? ' · continues one conversation' : ''}`, h('div', { class: 'pre' }, s.prompt)) : null);
}

export function renderSchedules() {
  const list = (desk().schedules || []).slice().sort((a, b) => (Number(!!b.enabled) - Number(!!a.enabled)) || String(a.name).localeCompare(String(b.name)));
  $('#schedules-count').textContent = list.length ? String(list.length) : '';
  const items = list.map((s) => ({ key: `s:${s.id}`, sig: sigOf(s, wsName(s.workspace)), render: () => scheduleItem(s) }));
  if (!items.length) items.push({ key: 'empty', sig: 'e', render: () => h('div', { class: 'empty empty-sm' }, 'No legacy schedules. Routines live in each project.') });
  const container = $('#schedule-list');
  // Unlike a text edit, a focused switch must still reflect the server's hold/dispatch state.
  const toggle = container.querySelector('[role=switch]:focus');
  const key = toggle?.closest('[data-key]')?.dataset.key;
  reconcile(container, items, toggle);
  if (key && document.activeElement !== toggle) {
    container.querySelector(`[data-key="${CSS.escape(key)}"] [role=switch]`)?.focus({ preventScroll: true });
  }
}

// Pending receipts and in-flight guards outlive polled card DOM and definition revisions.
export const routineRequests = new Map();
export const pendingRoutines = new Map();
export const automationBusy = new Set();

export async function automationAction(btn, key, fn) {
  if (automationBusy.has(key)) return;
  automationBusy.add(key);
  try { return await act(btn, fn, 'Updated', () => pollSoon()); }
  finally { automationBusy.delete(key); }
}

export function routineControls(r, showToggle = true) {
  const box = h('div', { class: 'routine-actions' });
  const control = (label, action) => {
    const b = h('button', { type: 'button', class: 'btn btn-xs', 'data-action': action }, label);
    b.addEventListener('click', () => automationAction(b, `routine:${r.id}`, async () => {
      let payload = { revision: r.revision, action };
      if (action === 'run_now') {
        if (!routineRequests.has(r.id)) {
          routineRequests.set(r.id, { request_id: crypto.randomUUID(), revision: r.revision });
          pendingRoutines.set(r.id, r);
        }
        payload = { ...payload, ...routineRequests.get(r.id) };
      }
      try {
        const result = await api('POST', `/api/routines/${enc(r.id)}/action`, payload);
        if (action === 'run_now') {
          const run = result.run;
          if (!run || typeof run !== 'object' || Array.isArray(run) || !Number.isSafeInteger(run.id) || !Number.isSafeInteger(run.task_id)) {
            throw new ApiError(0, 'unreachable', 'The Run now response was incomplete. Retry to find the original occurrence without starting another.');
          }
        }
        if (action === 'run_now') { routineRequests.delete(r.id); pendingRoutines.delete(r.id); }
        return result;
      } catch (err) {
        if (action === 'run_now' && [400, 404, 409].includes(err.status)) { routineRequests.delete(r.id); pendingRoutines.delete(r.id); }
        throw err;
      }
    }));
    return b;
  };
  add(box, [
    control('Run now', 'run_now'),
    !r.archived ? [
      showToggle ? control(r.enabled ? 'Pause' : 'Resume', r.enabled ? 'pause' : 'resume') : null,
      h('button', { type: 'button', class: 'btn btn-xs', onclick: () => routineEditor(r) }, 'Edit'),
      r.conversation === 'continue' ? control('Start fresh', 'fresh_next') : null,
      confirmBtn({ key: `routine-archive:${r.id}:${r.revision}`, cls: 'btn btn-xs btn-danger', label: 'Archive', armedLabel: 'Confirm archive',
        title: 'Stop future occurrences; keep current work and history.',
        run: (b) => automationAction(b, `routine:${r.id}`, () => api('DELETE', `/api/routines/${enc(r.id)}`, { revision: r.revision })) }),
    ] : h('span', { class: 'hint' }, 'Definition no longer active; recover the pending request only.'),
  ]);
  return box;
}

export function routineItem(routine) {
  const r = routine;
  const repeat = r.repeat || {};
  const weekly = repeat.kind === 'weekly';
  const schedule = weekly
    ? `${(repeat.weekdays || []).map((d) => ['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun'][d - 1]).join(', ')} ${repeat.time}, ${repeat.timezone === 'UTC' ? 'UTC' : 'this computer’s time'}`
    : `${everyText(repeat.every_minutes)} (elapsed time; timestamps shown on this computer)`;
  const last = r.last_run;
  return h('article', { class: 'feed-item routine', 'data-routine-id': r.id },
    h('h3', null, r.name || r.id),
    h('p', { class: 'hint' },
      agentChip(r.agent_id, agentById(r.agent_id)?.name || r.agent_id), ' · ', wsName(r.workspace)),
    h('p', null, schedule),
    technicalDetails('Technical details', [h('p', null, `Routine ${r.id} · revision ${r.revision}`), weekly ? h('p', { class: 'hint' }, repeat.timezone === 'UTC'
      ? 'UTC (fixed universal time): the time never shifts with daylight saving.'
      : 'Local time is the host local time of this computer; a DST gap skips the slot and a fold uses the earlier instant.') : null]),
    h('p', null, 'Next: ', r.enabled && r.next_run_at ? [clockEl(r.next_run_at), ' (browser time)'] : r.enabled ? 'Awaiting scheduler' : 'Paused'),
    last ? h('p', null, 'Last: ', h('button', { type: 'button', class: 'linkish', onclick: () => openTask(last.task_id) }, taskCode(last.task_id)),
      ' · ', last.status, last.result ? [' · ', last.result] : null, last.reason ? [' · ', last.reason] : null) : h('p', { class: 'muted' }, 'No occurrences yet.'),
    r.current_task_id ? h('p', null, 'Current: ', h('button', { type: 'button', class: 'linkish', onclick: () => openTask(r.current_task_id) }, taskCode(r.current_task_id), ' ', r.current_mission?.title || '')) : null,
    r.paused_reason ? h('p', { class: 'routine-reason', role: 'status' }, r.paused_reason) : null,
    routineRequests.has(r.id) ? h('p', { class: 'hint' }, 'Run now request pending. Retry recovers the original request, even after an edit.') : null,
    routineControls(r));
}

export function renderRoutineList(container, routines) {
  reconcile(container, routines.length ? routines.map((r) => ({
    key: `routine:${r.id}`, sig: sigOf(r, routineRequests.get(r.id)), render: () => routineItem(r),
  })) : [{ key: 'empty', sig: 'empty', render: () => h('p', { class: 'empty empty-sm' }, 'No routines yet.') }]);
}

export function projectRoutines(project) {
  const active = (desk().routines || []).filter((r) => r.workspace_id === project.id);
  const pending = [...pendingRoutines.values()].filter((r) => r.workspace_id === project.id && !active.some((a) => a.id === r.id)).map((r) => ({ ...r, archived: true }));
  return [...active, ...pending];
}

export function routineEditor(routine = null, workspace = '', seed = null) {
  let dialog = $('#routine-editor');
  if (!dialog) { dialog = h('dialog', { id: 'routine-editor', 'aria-label': 'Routine editor' }); document.body.append(dialog); }
  if (dialog.open) { dialog.focus(); return; }
  const r = routine;
  const mission = r?.mission || seed?.mission || {};
  const repeat = r?.repeat || (seed
    ? { kind: 'weekly', weekdays: [1], time: '09:00', timezone: 'UTC' }
    : { kind: 'interval', every_minutes: 60 });
  const f = h('form', { class: 'form-grid' });
  const field = (label, name, value, attrs = {}) => h('label', { class: 'field' }, h('span', null, label), h('input', { name, value: value ?? '', ...attrs }));
  const select = (label, name, value, options) => h('label', { class: 'field' }, h('span', null, label),
    h('select', { name, 'aria-label': label }, options.map(([v, text]) => h('option', { value: v, selected: String(v) === String(value) }, text))));
  const agents = missionAgents();
  const agentId = r?.agent_id || seed?.agent || '';
  const agentOptions = agents.map((a) => [a.id, a.name]);
  if ((seed || r) && !agents.some((a) => a.id === agentId)) {
    agentOptions.unshift([agentId || '', agentId ? `${agentById(agentId)?.name || agentId} (unavailable)` : 'Choose an agent']);
  }
  const agentField = select('Agent', 'agent', agentId, agentOptions);
  const model = modelPicker({ value: mission.model || '' });
  const updateModel = () => {
    const a = agentById($('select', agentField).value);
    model.refresh({ agentModel: a?.model || '', runtimeId: a?.tool || desk().settings?.default_tool || '' });
  };
  $('select', agentField).addEventListener('change', updateModel);
  updateModel();
  const weekdays = h('fieldset', { class: 'routine-weekdays' }, h('legend', null, 'Weekdays'),
    ['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun'].map((day, i) => h('label', null,
      h('input', { type: 'checkbox', name: 'weekdays', value: i + 1, checked: (repeat.weekdays || [1]).includes(i + 1) }), day)));
  const interval = field('Every (minutes)', 'every_minutes', repeat.every_minutes || 60, { type: 'number', min: 5, max: 10080 });
  const weekly = h('div', null, weekdays, field('Time (24-hour HH:MM)', 'time', repeat.time || '09:00', { type: 'time' }),
    select('Timezone', 'timezone', repeat.timezone || 'local', [['local', 'This computer’s time'], ['UTC', 'UTC (fixed universal time)']]),
    h('p', { class: 'hint' }, 'Weekly times follow this computer’s clock, not the browser’s. Pick UTC for a time that never shifts.'),
    technicalDetails('Technical details', [h('p', { class: 'hint' }, `Local means the computer running ${personal().product}, not the browser. DST gaps skip the slot; folds use the earlier instant. UTC never shifts with DST.`)]));

  const error = h('p', { class: 'routine-reason', role: 'alert' });
  const save = h('button', { type: 'submit', class: 'btn btn-primary' }, r ? 'Save routine' : 'Create routine');
  const cancel = h('button', { type: 'button', class: 'btn', onclick: () => { if (!save.classList.contains('busy')) dialog.close(); } }, 'Cancel');
  dialog.oncancel = (e) => { if (save.classList.contains('busy')) e.preventDefault(); };
  f.append(h('h2', null, r ? `Edit routine · revision ${r.revision}` : 'New routine'),
    field('Name', 'name', r?.name || seed?.name, { required: true, maxlength: 120 }),
    field('Project folder', 'workspace', r?.workspace || (seed ? workspace : workspace || ls.get(K.workspace, '')), { required: true, list: 'ws-options', disabled: !!r }),
    agentField,
    field('Mission title', 'title', mission.title, { required: true, maxlength: 200 }),
    h('label', { class: 'field' }, h('span', null, 'Brief'), h('textarea', { name: 'brief', required: true, rows: 4, value: mission.brief || '' })),
    field('Done when', 'done_when', mission.done_when, { required: true, maxlength: 2000 }),
    select('Priority', 'priority', mission.priority || 'p2', ['p0', 'p1', 'p2', 'p3'].map((p) => [p, p])),
    h('div', { class: 'field', role: 'group', 'aria-label': 'Routine model' }, h('span', null, 'Model'), model),
    select('Repeat', 'repeat_kind', repeat.kind, [['interval', 'Interval'], ['weekly', 'Weekly']]), interval, weekly,
    select('Conversation', 'conversation', r?.conversation || 'fresh', [['fresh', 'Fresh each occurrence'], ['continue', "Continue this routine's private conversation"]]),
    field('Pause after failures', 'pause_after_failures', r?.pause_after_failures || 3, { type: 'number', min: 1, required: true }),
    h('label', { class: 'check' }, h('input', { name: 'enabled', type: 'checkbox', checked: r?.enabled ?? !seed }), 'Enabled'),
    seed ? h('p', { class: 'hint' }, 'Enable to run on the chosen schedule. Otherwise save paused and resume later. Krino calculates the next occurrence on its own clock and shows it in Routines after saving. Your mission draft stays unchanged.') : null,
    error, h('div', { class: 'form-actions' }, cancel, save));
  const updateRepeat = () => {
    const isWeekly = formValue(f, 'repeat_kind') === 'weekly';
    interval.hidden = isWeekly; weekly.hidden = !isWeekly;
  };
  f.elements.namedItem('repeat_kind').addEventListener('change', updateRepeat);
  updateRepeat();
  f.addEventListener('submit', async (e) => {
    e.preventDefault();
    const val = (name) => formValue(f, name);
    error.textContent = '';
    if (!missionAgents().some((a) => a.id === val('agent'))) {
      error.textContent = 'Choose an available agent for this routine.';
      return;
    }
    if (model.incomplete) {
      error.textContent = 'Enter a model ID, or pick another model.';
      return;
    }
    const body = {
      name: val('name'), agent: val('agent'),
      mission: { title: val('title'), brief: val('brief'), done_when: val('done_when'), priority: val('priority') },
      repeat: val('repeat_kind') === 'weekly'
        ? { kind: 'weekly', weekdays: $$('input[name="weekdays"]:checked', f).map((el) => Number(el.value)), time: val('time'), timezone: val('timezone') }
        : { kind: 'interval', every_minutes: Number(val('every_minutes')) },
      conversation: val('conversation'), enabled: f.elements.namedItem('enabled').checked, pause_after_failures: Number(val('pause_after_failures')),
    };
    if (model.value || r?.mission?.model) body.mission.model = model.value || null;
    if (r) body.revision = r.revision; else body.workspace = val('workspace');
    const res = await act(save, async () => {
      const saved = await api('POST', r ? `/api/routines/${enc(r.id)}` : '/api/routines', body);
      if (seed && (!saved?.routine?.id || !Number.isSafeInteger(saved.routine.workspace_id))) {
        throw new ApiError(0, 'unreachable', 'Routine save could not be confirmed. Check the project’s routines before retrying.');
      }
      return saved;
    }, 'Routine saved', (err) => {
      error.textContent = `${err.code}: ${err.message}${err.code === 'REVISION_CHANGED' ? ' Close and reopen to review the new revision. This draft was not replayed.' : ''}`;
    });
    if (res) {
      dialog.close();
      if (seed) {
        $('#dlg-new').close();
        const hash = `#/projects/${enc(res.routine.workspace_id)}`;
        if (location.hash === hash) selectProjectTab('routines', false);
        else {
          requestProjectTab('routines');
          location.hash = hash;
        }
      }
    }
  });
  dialog.replaceChildren(f);
  dialog.showModal();
}

export function queueItem(lane) {
  const project = (desk().workspaces || []).find((w) => w.id === lane.project_id);
  const session = sessionById(lane.session_id);
  const control = (label, action) => {
    const b = h('button', { type: 'button', class: 'btn btn-xs' }, label);
    b.addEventListener('click', () => automationAction(b, `queue:${lane.agent_id}:${lane.project_id}`, async () => {
      const res = await api('POST', `/api/agents/${enc(lane.agent_id)}/queues/${lane.project_id}/action`, { revision: lane.revision, action });
      if (ap.id === lane.agent_id) loadAgent(false);
      return res;
    }));
    return b;
  };
  return h('article', { class: 'feed-item queue-lane', 'data-project-id': lane.project_id },
    h('h3', null, project?.name || project?.path || `Project ${lane.project_id}`, ' · ', agentById(lane.agent_id)?.name || lane.agent_id),
    h('p', null, lane.paused ? 'Paused' : 'Active'),
    lane.reason ? h('p', { class: 'routine-reason' }, lane.reason) : null,
    lane.session_id ? h('p', null, 'Current conversation: ', sessLink(lane.session_id, lane.session?.name)) : h('p', null, 'No standing conversation yet.'),
    session?.draining || session?.quarantine_reason ? h('p', { class: 'routine-reason' }, activityText(session)) : null,
    lane.current_mission ? h('p', null, lane.current_mission.queue_state === 'queued_not_started' ? `${lane.current_mission.held_reason}: ` : 'Running/current: ', h('button', { type: 'button', class: 'linkish', onclick: () => openTask(lane.current_mission.id) }, lane.current_mission.code || taskCode(lane.current_mission.id), ' ', lane.current_mission.title)) : null,
    h('p', { class: 'hint' }, 'Pausing stops new work from starting in this queue. Work already running carries on.'),
    technicalDetails('Technical details', [h('p', null, `Queue revision ${lane.revision}`), h('p', { class: 'hint' }, 'Queue Pause gates the general root queue, including override/reassignment workers, not routine occurrences or team children. Active work is not preempted. Team children, routine occurrences, dependency escapes, isolated workspaces, different-harness overrides and reassignments use separate worker routes.')]),
    h('ol', { class: 'queue-entries' }, (lane.entries || []).map((entry) => h('li', null,
      h('button', { type: 'button', class: 'linkish', onclick: () => openTask(entry.id) }, entry.code || taskCode(entry.id), ' ', entry.title),
      ` · ${entry.priority} · ${entry.queue_state === 'queued_not_started' ? entry.held_reason : entry.held_reason ? 'Held' : entry.ready ? 'Ready' : 'Waiting for dependencies'}`,
      entry.route ? technicalDetails('Technical details',[h('p',null,entry.route)]) : null,
      entry.held_reason && entry.queue_state !== 'queued_not_started' ? h('p', null, entry.held_reason) : null,
      sessionById(entry.owner_session)?.draining || sessionById(entry.owner_session)?.quarantine_reason ? h('p', { class: 'routine-reason' }, activityText(sessionById(entry.owner_session))) : null,
      entry.route_reason ? h('p', { class: 'hint' }, entry.route_reason) : null))),
    h('p', { class: 'hint' }, 'Order: priority p0 first, then mission id. Dependency-blocked work does not block ready work behind it.'),
    h('div', { class: 'routine-actions' }, openSessionBtn(lane.session_id),
      agentById(lane.agent_id)?.builtin ? null : [control(lane.paused ? 'Resume queue' : 'Pause queue', lane.paused ? 'resume' : 'pause'), control('Start fresh', 'fresh_next')]));
}

export function renderAgentQueues(agent) {
  const lanes = (desk().standing_queues || []).filter((l) => l.agent_id === agent.id);
  if (agent.mode !== 'standing') {
    const paused = lanes.filter((l) => l.paused);
    return paused.length ? technicalDetails('Paused older queue', [
      h('p', { class: 'hint' }, 'This agent no longer works through per-project queues, but these queues are still paused. Resume or restart them to finish the old work.'),
      ...paused.map(queueItem)]) : null;
  }
  return h('section', { class: 'card panel', 'aria-label': 'Standing queues' }, h('h2', null, 'Per-project queues'),
    lanes.length ? lanes.map(queueItem) : h('p', { class: 'muted' }, 'No assigned queues yet.'));
}

export function knowledgeItem(k) {
  const tags = Array.isArray(k.tags) ? k.tags : String(k.tags || '').split(',').map((t) => t.trim()).filter(Boolean);
  const by = k.created_by ? (sessionName(k.created_by) || fromLabel(k.created_by)) : '';
  return h('article', { class: 'feed-item' },
    h('div', { class: 'feed-top' }, icon('book', 'ico-sm'), k.kind ? h('span', { class: 'chip' }, k.kind) : null,
      k.workspace ? h('span', { class: 'who', title: wsPath(k.workspace) }, wsName(k.workspace)) : null, timeEl(k.at ?? k.created_at)),
    h('div', { class: 'feed-title' }, k.title || 'Untitled'),
    k.body ? h('div', { class: 'feed-body' }, expandable(md(k.body), `kn:${k.id}`, isLong(k.body, 6, 480))) : null,
    tags.length || by ? h('div', { class: 'feed-tags' }, tags.map((t) => h('span', { class: 'chip chip-outline' }, t)), by ? h('span', { class: 'feed-by', title: by }, `by ${by}`) : null) : null);
}

export function formValue(form, name) {
  const el = form.elements.namedItem(name);
  return el ? String(el.value || '').trim() : '';
}

// Memory kept without a project: read it here, or add more. Reading never writes.
export function openMemoryItem(k) {
  const dlg = $('#dlg-memory');
  $('#memory-title').textContent = 'Memory';
  $('#memory-form').hidden = true;
  $('#memory-read').hidden = false;
  $('#memory-read').replaceChildren(knowledgeItem(k));
  if (!dlg.open) dlg.showModal();
}

export function openAddMemory() {
  const dlg = $('#dlg-memory');
  $('#memory-title').textContent = 'Add to memory';
  $('#memory-read').hidden = true;
  $('#memory-read').replaceChildren();
  $('#memory-form').hidden = false;
  if (!dlg.open) dlg.showModal();
  $('#memory-form').elements.namedItem('title').focus();
}

export function setupSideForms() {
  $('#memory-form').addEventListener('submit', async (e) => {
    e.preventDefault();
    const f = e.currentTarget;
    const title = formValue(f, 'title');
    const body = formValue(f, 'body');
    if (!title || !body) { toast('Add a title and a body.', 'error'); return; }
    const payload = { title, body };
    for (const name of ['kind', 'workspace', 'tags']) if (formValue(f, name)) payload[name] = formValue(f, name);
    const res = await act(f.querySelector('[type="submit"]'), () => api('POST', '/api/knowledge', payload), 'Added to memory');
    if (res) { f.reset(); $('#dlg-memory').close(); }
  });

  $('#unscoped-post-form').addEventListener('submit', async (e) => {
    e.preventDefault();
    const f = e.currentTarget;
    const subject = formValue(f, 'subject');
    const body = formValue(f, 'body');
    if (!subject || !body) { toast('Add a subject and a message.', 'error'); return; }
    const res = await act(f.querySelector('[type="submit"]'), () => api('POST', '/api/mail', { subject, body }), 'Posted');
    if (res) { f.reset(); $('#unscoped-post-add').open = false; }
  });

  $('#schedule-form').addEventListener('submit', async (e) => {
    e.preventDefault();
    const f = e.currentTarget;
    const name = formValue(f, 'name');
    const prompt = formValue(f, 'prompt');
    const workspace = formValue(f, 'workspace');
    const every = Math.round(Number(formValue(f, 'every_minutes')));
    if (!name || !prompt || !workspace) { toast('Name, workspace and prompt are required.', 'error'); return; }
    if (!Number.isFinite(every) || every < 5) { toast('Schedules run at most every 5 minutes.', 'error'); return; }
    const body = { name, prompt, workspace, every_minutes: every, fresh_conversation: f.elements.namedItem('fresh_conversation').checked };
    const res = await act(f.querySelector('[type="submit"]'), () => api('POST', '/api/schedules', body), 'Schedule added');
    if (res) { f.reset(); $('#schedule-add').open = false; }
  });

  // Prefill the schedule's workspace with the remembered one.
  $('#schedule-add').addEventListener('toggle', () => {
    const ws = $('#schedule-form').elements.namedItem('workspace');
    if ($('#schedule-add').open && !ws.value) ws.value = ls.get(K.workspace, '') || '';
  });
}


// ---------- new mission ----------

export const PERM_HINT = {
  guarded: 'Guarded: full tools, but it asks before publishing or contacting anyone (with the engineering pack, git push is also blocked).',
  autopilot: 'Autopilot: may publish without a separate publishing prompt. Folder grants and tool restrictions still apply.',
  'read-only': 'Read-only: it investigates and reports without changing files.',
};

export const toolText = (tool) => { const t = tool || desk().settings?.default_tool; return toolLabel(t) || TOOL_LABEL[t] || cap(t || 'CLI'); };
export const modelText = (model, tool = '') => {
  if (String(model || '').startsWith('tier:')) {
    const r = resolveModelSpec(model, '', '', runtimeTiers(tool || desk().settings?.default_tool));
    return r.ok ? r.text : r.text;
  }
  return model || desk().settings?.default_model || 'default model';
};
export const hasEngineering = (a) => !!a && (a.addons || []).includes('engineering');
export const PRIORITIES = ['p0', 'p1', 'p2', 'p3'];
// A mission can be edited until an agent takes it.
// Editable until an agent has run it; after that, reassigning starts fresh with changes.
export const isQueued = (t) => !!t && !fixedReviewTeam(t) && t.status === 'open' && !t.owner_session && !t.has_run;

// The same form edits a mission that hasn't started (compose.task); otherwise it creates one.
export const compose = { task: null, project: '', conversation: false };
const composeRevisions = new Map();

function composeDraftScope() {
  return compose.project ? `:${enc(compose.project)}${compose.conversation ? ':conversation' : ''}` : '';
}
function composeDraftKey() { return K.compose + composeDraftScope(); }
function composeRefsKey() { return compose.task ? `mission:${compose.task.id}` : 'new-work' + composeDraftScope(); }
function composeRevision(key = composeDraftKey()) { return composeRevisions.get(key) || 0; }
function bumpComposeRevision(key) {
  const revision = composeRevision(key) + 1;
  composeRevisions.set(key, revision);
  return revision;
}

export function composeForm() { return $('#new-form'); }

// The one shared model picker, mounted in the form's Model field.
export function composePicker() {
  const mount = $('#nw-model-mount');
  return $('.model-picker', mount) || mount.appendChild(modelPicker());
}

export function saveCompose() {
  if (compose.task) return; // editing never touches the new-mission draft
  bumpComposeRevision(composeDraftKey());
  const f = composeForm();
  ls.set(composeDraftKey(), {
    brief: f.elements.namedItem('brief').value,
    criteria: readCriteria(false),
    done_when: f.elements.namedItem('done_when').value,
    workspace: f.elements.namedItem('workspace').value,
    agent: f.elements.namedItem('agent').value,
    review: $('#nw-review').checked,
    reviewer: $('#nw-reviewer').value,
    reviewRetry: compose.reviewRetry,
    priority: f.elements.namedItem('priority').value,
    tool: f.elements.namedItem('tool').value,
    model: composePicker().value,
    specificModel: composePicker().incomplete,
    permissions: f.elements.namedItem('permissions').value,
    requires_worker_tools: $('#nw-worker-tools').checked,
    worktree: f.elements.namedItem('worktree').checked,
  });
}

// Fills an agent <select> with the agents you can give missions to; the default agent comes first.
// When editing, the mission's own agent stays selectable and "the default agent" (null) is offered.
export function fillAgentSelect(sel, selected, editing = false) {
  const list = missionAgents().slice().sort((a, b) => (Number(isDefaultAgent(b)) - Number(isDefaultAgent(a))) || byName(a, b));
  const opts = list.map((a) => h('option', { value: a.id }, isDefaultAgent(a) ? `${a.name} (default)` : a.name));
  if (editing) {
    if (selected && !list.some((a) => a.id === selected)) opts.push(h('option', { value: selected }, `${agentById(selected)?.name || selected} (archived)`));
    opts.push(h('option', { value: '' }, 'Default agent'));
    sel.replaceChildren(...opts);
    sel.value = selected || '';
    return;
  }
  if (selected && !list.some((a) => a.id === selected)) {
    // Keep a stale selection visible. A different lead needs an explicit choice.
    opts.unshift(h('option', { value: selected, disabled: true }, `${agentById(selected)?.name || selected} (unavailable)`));
  }
  if (!opts.length) opts.push(h('option', { value: '' }, 'The default agent'));
  sel.replaceChildren(...opts);
  const fallback = list.find(isDefaultAgent) || list[0];
  sel.value = selected || fallback?.id || '';
}

export function setComposeMode(task, project = '', conversation = false) {
  compose.task = task || null;
  compose.project = project;
  compose.conversation = conversation;
  const editing = !!task;
  const f = composeForm();
  $('#new-title').textContent = editing ? `Edit ${task.code || `T-${task.id}`}` : conversation ? 'New conversation' : 'What should the team handle?';
  $('#nw-title-row').hidden = !editing;
  $('#nw-brief-label').textContent = conversation ? 'Message' : 'Your brief';
  $('#nw-brief').placeholder = conversation ? 'What would you like to discuss?' : 'Describe the outcome you want and any constraints.';
  for (const sel of ['#nw-done-row', '#nw-criteria-group', '#nw-priority-row']) $(sel).hidden = conversation;
  $('#nw-review-row').hidden = editing || conversation;
  $('#nw-agent-label').textContent = conversation ? 'Agent' : 'Lead agent';
  $('#nw-lead').setAttribute('aria-label', conversation ? 'Conversation agent' : 'Mission team');
  // A freeform conversation is not a mission, so it has no mission team heading.
  $('.home-team-title').hidden = conversation;
  for (const el of $$('.home-assistant-step')) el.hidden = conversation;
  $('#nw-inbox-step').hidden = editing || conversation;
  const ws = f.elements.namedItem('workspace');
  ws.disabled = editing || !!project;
  ws.title = editing ? `${wsPath(task.workspace)}\nA mission’s project can’t change once it’s created.` : '';
  // Only New mission shows a folder it can't change; elsewhere the fixed folder is just noise.
  $('#nw-project').hidden = ws.disabled && (editing || conversation);
  $('#nw-convo').hidden = editing;
  $('#nw-convo').textContent = conversation ? 'Start conversation' : 'Just a conversation';
  $('#nw-convo').classList.toggle('btn-primary', conversation);
  $('#nw-convo').classList.toggle('btn-ghost', !conversation);
  for (const sel of ['#nw-routine', '#nw-board', '#nw-start']) $(sel).hidden = editing || conversation;
  $('#nw-save').hidden = !editing;
  $('#nw-cancel').hidden = !editing;
  fillComposeTools(task);
}

// Populate CLI options dynamically from registered runtimes.
function fillComposeTools(task, keepChoices = false) {
  const f = composeForm();
  const perm = f.elements.namedItem('permissions');
  const tool = f.elements.namedItem('tool');
  const prevTool = tool.value;
  const prevPerm = perm.value;
  const rtOpts = [
    h('option', { value: '' }, 'The agent’s CLI'),
    ...runtimeList().map((rt) => h('option', { value: rt.id }, rt.name)),
  ];
  tool.replaceChildren(...rtOpts);
  for (const o of [...perm.options]) if (o.dataset.extra) o.remove();
  if (task?.tool && ![...tool.options].some((o) => o.value === task.tool)) {
    tool.append(h('option', { value: task.tool, dataset: { extra: '1' } }, toolText(task.tool)));
  } else if (keepChoices && prevTool && ![...tool.options].some((o) => o.value === prevTool)) {
    tool.append(h('option', { value: prevTool, disabled: true, dataset: { extra: '1' } }, `${prevTool} (unavailable)`));
  }
  tool.value = task ? (task.tool || '') : prevTool;
  const selectedPerm = task?.permissions || (keepChoices ? prevPerm : '');
  if (selectedPerm && ![...perm.options].some((o) => o.value === selectedPerm)) {
    perm.append(h('option', { value: selectedPerm, dataset: { extra: '1' } }, permLabel(selectedPerm)));
  }
  if (keepChoices) perm.value = selectedPerm;
}

// Only prevent choices the existing launch path cannot execute. In particular,
// a native CLI or an ordinary dispatch server need not have relay worker tools.
function assignmentIssue(runtime, model, workspace, agent) {
  const agentFix = agent ? { href: `#/agents/${enc(agent.id)}`, label: 'Edit agent' } : { href: '#/settings/clis', label: 'Configure CLI' };
  const cliFix = { href: '#/settings/clis', label: 'Configure CLI' };
  if (!runtime) return { message: 'Choose an available CLI.', fix: agentFix };
  if (runtime.driver !== 'relay') return null;
  const cfg = runtime.config || {};
  if (cfg.machine_id && Array.isArray(desk().machine_choices) && !desk().machine_choices.some((m) => m.id === cfg.machine_id)) {
    return { message: 'The paired machine is unavailable.', fix: cliFix };
  }
  if (!String(cfg.cli || '').trim()) return { message: 'The relay needs a remote executable.', fix: cliFix };
  if (cfg.adapter !== 'opencode') return null;
  if (cfg.worker_tools !== true) return { message: 'The OpenCode relay needs worker tools enabled.', fix: cliFix };
  const project = allProjects().find((p) => normPath(p.path) === normPath(workspace));
  const folder = String(project?.remote_dirs?.[runtime.id] || '').trim() || String(cfg.default_workdir || '').trim();
  if (!folder) return {
    message: 'The OpenCode relay needs a remote folder.',
    fix: project ? { href: `#/projects/${enc(project.id)}`, label: 'Edit project directories' } : cliFix,
  };
  if (!model.ok || !model.model?.includes('/')) return { message: 'The OpenCode relay needs a provider/model selection.', fix: agentFix };
  return null;
}

function updateReview(lead, model, selected, workspace) {
  const reviewing = !compose.task && !compose.conversation && $('#nw-review').checked;
  $('#nw-lead-note').hidden = compose.conversation;
  $('#nw-review-options').hidden = $('#nw-review-terms').hidden = !reviewing;
  $('#nw-inbox-edge').textContent = reviewing ? 'Ready for your decision' : 'Returns the result';
  const agents = missionAgents();
  const missingLead = !compose.task && lead && !agents.some((a) => a.id === lead);
  for (const btn of [$('#nw-board'), $('#nw-convo')]) {
    btn.disabled = !!missingLead || reviewing || btn.classList.contains('busy');
  }
  let error = missingLead ? 'The saved lead is unavailable. Choose another agent.' : '';
  let conflict = false;
  let fix = null;
  const select = $('#nw-reviewer');
  if (reviewing || selected !== undefined) {
    const id = selected ?? select.value;
    const choices = agents.filter((a) => a.id !== lead && a.name?.trim()).sort(byName);
    const reviewer = choices.find((a) => a.id === id);
    const stale = id && !reviewer;
    if (setSig(select, sigOf(choices.map((a) => [a.id, a.name]), stale && id, lead))) {
      select.replaceChildren(h('option', { value: '' }, 'Choose a reviewer'),
        ...choices.map((a) => h('option', { value: a.id }, a.name)));
      if (stale) select.append(h('option', { value: id, disabled: true },
        `${agentById(id)?.name || id} (${id === lead ? 'now lead' : 'unavailable'})`));
    }
    select.value = id;
    const hint = $('#nw-reviewer-hint');
    hint.hidden = !reviewer;
    if (reviewing) {
      const settings = desk().settings || {};
      const tool = reviewer?.tool || settings.default_tool || 'copilot';
      const runtime = runtimeList().find((rt) => rt.id === tool);
      const resolved = resolveModelSpec('', reviewer?.model, settings.default_model, runtimeTiers(tool));
      if (reviewer) renderNewWorkRuntime({ runtime, tool, model: resolved, permissionLabel: 'Read-only requested' }, hint);
      const overrides = [
        $('#nw-tool').value && 'CLI', (model.value || model.incomplete) && 'model',
        $('#nw-perm').value && 'permissions', $('#nw-priority').value !== 'p2' && 'priority',
        $('#nw-worktree').checked && 'worktree', $('#nw-worker-tools').checked && 'required Krino tools',
        $('#nw-criteria').childElementCount && 'acceptance criteria',
      ].filter(Boolean);
      conflict = overrides.length > 0;
      if (!lead || !agentById(lead)?.name?.trim()) error = 'Choose a lead agent for independent review.';
      else if (conflict) error = `Reset ${overrides.join(', ')} under More or turn review off to keep your settings.`;
      else if (!choices.length) error = 'Independent review needs a second active agent.';
      else if (!reviewer) error = 'Choose an available reviewer different from the lead.';
      else {
        const issue = assignmentIssue(runtime, resolved, workspace, reviewer);
        if (issue) { error = `Reviewer: ${issue.message}`; fix = issue.fix; }
        else if (!resolved.ok) {
          error = `Check the reviewer’s model. ${resolved.text}`;
          fix = { href: `#/agents/${enc(reviewer.id)}`, label: 'Edit agent' };
        }
      }
    }
  }
  return { error, conflict, fix };
}

export function updateCompose(selectedReviewer) {
  const f = composeForm();
  const picked = f.elements.namedItem('agent').value;
  // While editing, '' means whichever agent is the default when the mission starts.
  const byDefault = !!compose.task && picked === '';
  const a = agentById(picked) || (picked === '' ? agentById(desk().settings?.default_agent) : null);
  const s = desk().settings || {};
  const addons = (a?.addons || []).map((id) => addonById(id)?.name || id);
  const tool = f.elements.namedItem('tool');
  const effectiveTool = tool.value || a?.tool || s.default_tool || 'copilot';
  const selectedRuntime = runtimeList().find((rt) => rt.id === effectiveTool);
  const dispatchOnly = selectedRuntime?.capabilities?.dispatch_only || selectedRuntime?.driver === 'opencode-server'
    || (selectedRuntime?.driver === 'relay' && selectedRuntime.config?.worker_tools === false);
  $('#nw-worker-tools-hint').textContent = dispatchOnly
    ? 'Dispatch-only. Choose a local worker or enable worker tools on a paired relay to collaborate.' : '';
  $('#nw-agent-hint').replaceChildren(...(a && (addons.length || byDefault) ? [
    icon('bot', 'ico-sm'),
    addons.length ? h('span', null, `Add-ons: ${addons.join(', ')}`) : null,
    byDefault ? h('span', { class: 'ah-addons' }, `Currently ${a.name}. The default agent may change before this starts.`) : null,
  ].filter(Boolean) : []));
  const model = composePicker();
  model.refresh({ agentModel: a?.model || '', runtimeId: effectiveTool });
  const workspace = formValue(f, 'workspace') || wsPath(a?.project);
  const projectName = $('#nw-project-name');
  const project = !compose.task && allProjects().find((p) => normPath(p.path) === normPath(workspace));
  projectName.textContent = project?.name || '';
  projectName.hidden = !project?.name;
  // A folder fixed by the selected project reads as the project's name, not a disabled raw path; a choice keeps the field.
  $('#nw-project').classList.toggle('fixed-folder', f.elements.namedItem('workspace').disabled && !!project?.name);
  const folder = $('#nw-project-label');
  folder.textContent = workspace ? project?.name || wsName(workspace) : 'Choose project folder';
  folder.title = workspace;
  const [, cli] = runtimeDestination(selectedRuntime, effectiveTool);
  $('#nw-lead-runtime').textContent = selectedRuntime ? `Inside ${cli}` : 'Inside the lead’s CLI';
  const review = updateReview(picked, model, selectedReviewer, workspace);
  const issue = !compose.task && assignmentIssue(selectedRuntime, model.resolution, workspace, a);
  const startError = issue ? `Lead: ${issue.message}`
    : !compose.task && !model.ok ? 'Choose a model that is set up, or pick another.'
    : dispatchOnly && $('#nw-worker-tools').checked ? $('#nw-worker-tools-hint').textContent : '';
  const issueFix = review.error ? review.fix : issue?.fix;
  const message = $('#nw-review-error');
  const problem = review.error || startError;
  message.hidden = !problem;
  message.replaceChildren(problem);
  if (problem && issueFix) add(message, [' ', h('a', {
    href: issueFix.href,
    onclick: () => { saveCompose(); $('#dlg-new').close(); },
  }, issueFix.label)]);
  const start = $('#nw-start');
  // Save as planned never starts work, so only the mission's own checks can hold it back.
  const action = homeAction();
  const blocking = action === 'board' ? review.error : problem;
  setStartLabel(start, PRIMARY_LABEL[action]);
  start.disabled = !!blocking || start.classList.contains('busy');
  start.title = blocking || '';
  if (startError && !compose.task) $('#nw-convo').disabled = true;
  const perm = f.elements.namedItem('permissions');
  perm.options[0].textContent = a ? `The agent’s: ${permLabel(a.permissions || s.default_permissions || 'guarded')}` : 'The agent’s permissions';
  const effective = perm.value || a?.permissions || s.default_permissions || 'guarded';
  $('#nw-perm-hint').textContent = PERM_HINT[effective] || '';
  // Isolation is chosen when a mission is created; editing keeps it as it is.
  const eng = !compose.task && !compose.conversation && hasEngineering(a);
  const keepWorktree = !compose.task && !compose.conversation && $('#nw-review').checked && $('#nw-worktree').checked;
  $('#nw-worktree-row').hidden = !eng && !keepWorktree;
  if (!eng && !keepWorktree) $('#nw-worktree').checked = false;
  const more = $('#nw-more');
  const blocked = review.conflict || !model.ok || (dispatchOnly && $('#nw-worker-tools').checked);
  if (blocked) more.open = true;
  $('#nw-more-note').textContent = blocked ? 'Check settings' : 'Model, permissions, priority and completion criteria';
  f.elements.namedItem('workspace').placeholder = a?.project ? `${wsPath(a.project)} (its home project)` : 'C:\\src\\project';
  renderNewWorkRuntime({
    runtime: selectedRuntime, tool: effectiveTool, model: model.resolution, permissions: effective,
  });
  return { error: review.error, startError };
}

function loadNewWorkDraft(project, conversation, selectedAgent = '') {
  const f = composeForm();
  setComposeMode(null, project, conversation);
  const d = ls.get(composeDraftKey(), null) || {};
  f.elements.namedItem('title').value = '';
  f.elements.namedItem('brief').value = d.brief || '';
  editCriteria(d.criteria, conversation, () => { saveCompose(); updateCompose(); });
  $('#nw-review').checked = !conversation && !!d.review;
  compose.reviewRetry = conversation ? null : d.reviewRetry;
  f.elements.namedItem('done_when').value = d.done_when || '';
  f.elements.namedItem('workspace').value = project || (d.workspace ?? (ls.get(K.workspace, '') || projectList()[0]?.path || ''));
  fillAgentSelect(f.elements.namedItem('agent'), selectedAgent || d.agent);
  f.elements.namedItem('priority').value = PRIORITIES.includes(d.priority) ? d.priority : 'p2';
  for (const field of ['tool', 'permissions']) {
    const select = f.elements.namedItem(field);
    if (d.review && d[field] && ![...select.options].some((o) => o.value === d[field])) {
      select.append(h('option', { value: d[field], disabled: true, dataset: { extra: '1' } }, `${d[field]} (unavailable)`));
    }
    select.value = d[field] || '';
  }
  composePicker().value = d.model || '';
  if (d.specificModel && !d.model) composePicker().refresh({ custom: true });
  f.elements.namedItem('worktree').checked = !!d.worktree;
  $('#nw-worker-tools').checked = !!d.requires_worker_tools;
  $('#nw-more').open = !!(d.tool || d.model || d.permissions || d.requires_worker_tools || d.worktree || d.done_when || d.criteria?.length || (d.priority && d.priority !== 'p2'));
  // Only a private (folderless) project has no folder to choose; a folder-backed one keeps its folder row.
  const privateProject = !!project && allProjects().some((p) => p.managed && normPath(p.path) === normPath(project));
  $('#nw-project').open = f.parentElement.id === 'dlg-new' && !privateProject;
  syncNewWorkComposer(composeRefsKey());
  updateCompose(conversation ? '' : d.reviewer || '');
  if (selectedAgent) saveCompose();
}

// The Home primary button names the action it performs; the dialog's Start is always a mission.
const PRIMARY_LABEL = { start: 'Start mission', board: 'Save as planned', convo: 'Start conversation' };
// The action chosen under Home's composer; the dialog has no choice and always starts a mission.
function homeAction() {
  const picked = $('#nw-action');
  return picked.hidden ? 'start' : (picked.querySelector('input:checked')?.value || 'start');
}
function setStartLabel(btn, text) {
  const first = btn.firstChild;
  if (first?.nodeType === Node.TEXT_NODE) first.textContent = text;
  else btn.prepend(text);
}

function showComposeLayout(home) {
  const foot = $('.dialog-foot', composeForm());
  const start = $('#nw-start');
  const more = $('#nw-more');
  $('#nw-action').hidden = !home;
  if (home) {
    $('.brief-foot').append(start);
    $('.mission-inputs').append(more);
  } else {
    foot.insertBefore(start, $('#nw-save'));
    foot.before(more);
  }
  const alternate = $('#nw-alternate-actions');
  for (const id of ['nw-convo', 'nw-routine', 'nw-board']) {
    if (home) alternate.append($(`#${id}`));
    else foot.insertBefore($(`#${id}`), start);
  }
}

function mountNewWorkDialog() {
  const f = composeForm();
  const dlg = $('#dlg-new');
  if (f.parentElement !== dlg) dlg.append(f);
  f.setAttribute('aria-labelledby', 'new-title');
  showComposeLayout(false);
  $('#nw-project').open = true;
  return dlg;
}

function renderAssistantHandoff() {
  const agent = agentById(desk().assistant?.agent_id);
  const session = sessionById(assistantSessionId());
  const tool = session?.tool || agent?.tool;
  const runtime = runtimeList().find((rt) => rt.id === tool);
  const [machine, cli] = runtimeDestination(runtime, tool);
  $('#handoff-assistant-runtime').textContent = tool ? `${cli} · ${machine}` : 'Talk through the brief';
}

export function renderHomeBrief() {
  const f = composeForm();
  const dock = $('#home-brief');
  if ($('#dlg-new').open) return;
  renderAssistantHandoff();
  const project = activeProject();
  const scope = sigOf(auth.generation, project);
  const changedScope = f.parentElement !== dock || dock.dataset.scope !== scope;
  if (changedScope) {
    if (f.parentElement !== dock) { dock.append(f); showComposeLayout(true); }
    f.setAttribute('aria-labelledby', 'home-title');
    dock.dataset.scope = scope;
    loadNewWorkDraft(project, false);
  }
  const d = desk();
  const options = sigOf(missionAgents(), runtimeList(), d.settings, d.machine_choices, projectList());
  if (!changedScope && dock.dataset.sig !== options) {
    if (busy(f)) return;
    fillAgentSelect(f.elements.namedItem('agent'), $('#nw-agent').value);
    fillComposeTools(null, true);
    updateCompose();
  }
  dock.dataset.sig = options;
}

export function openNewWork(workspace = '', conversation = false, selectedAgent = '') {
  if (store.authFailed || !isSignedIn() || $('.busy', composeForm())) return;
  if (route.view === 'project' && !projectPage.detail) return;
  const project = workspace || (route.view === 'project' ? projectPage.detail.project.path : activeProject());
  const dlg = mountNewWorkDialog();
  loadNewWorkDraft(project, conversation, selectedAgent);
  if (!dlg.open) dlg.showModal();
  $('#nw-brief').focus();
}

export function openEditMission(id) {
  if (store.authFailed || !isSignedIn() || $('.busy', composeForm())) return;
  const t = taskById(id);
  if (!t) return;
  const code = t.code || `T-${t.id}`;
  if (!isQueued(t)) { toast(`${code} has already started, so it can’t be edited. Reassign it to start fresh, or message its agent.`, 'error'); return; }
  const dlg = mountNewWorkDialog();
  const f = composeForm();
  setComposeMode(t);
  f.elements.namedItem('title').value = t.title || '';
  f.elements.namedItem('brief').value = t.brief || '';
  editCriteria(t.criteria, !!t.workflow_step_run_id, saveCompose);
  f.elements.namedItem('done_when').value = t.done_when || '';
  // Read-only while editing, so the project's name reads better than a long path (the path is in its tooltip).
  f.elements.namedItem('workspace').value = wsName(t.workspace) || wsPath(t.workspace);
  fillAgentSelect(f.elements.namedItem('agent'), t.agent_id || '', true);
  f.elements.namedItem('priority').value = PRIORITIES.includes(t.priority) ? t.priority : 'p2';
  f.elements.namedItem('tool').value = t.tool || '';
  composePicker().value = t.model || '';
  f.elements.namedItem('permissions').value = t.permissions || '';
  f.elements.namedItem('worktree').checked = false;
  $('#nw-worker-tools').checked = !!t.requires_worker_tools;
  $('#nw-more').open = true;
  syncNewWorkComposer(composeRefsKey());
  updateCompose();
  if (!dlg.open) dlg.showModal();
  f.elements.namedItem('title').focus();
}

export async function saveEdit(btn) {
  const t = compose.task;
  if (!t) return;
  const f = composeForm();
  const dlg = $('#dlg-new');
  const code = t.code || `T-${t.id}`;
  const title = formValue(f, 'title');
  const brief = composeText(f.elements.namedItem('brief'));
  if (!title) { f.elements.namedItem('title').focus(); toast('Give the mission a title.', 'error'); return; }
  if (!brief) { f.elements.namedItem('brief').focus(); toast('Say what should get done.', 'error'); return; }
  const doneWhen = formValue(f, 'done_when');
  const agent = f.elements.namedItem('agent').value;
  const priority = f.elements.namedItem('priority').value;
  const tool = f.elements.namedItem('tool').value;
  const picker = composePicker();
  if (picker.incomplete) { $('#nw-more').open = true; picker.querySelector('input')?.focus(); toast('Enter a model ID, or pick another model.', 'error'); return; }
  const model = picker.value;
  const permissions = f.elements.namedItem('permissions').value;
  // Only what changed is sent. Null clears an override; a null agent means the default agent.
  const body = {};
  if (title !== String(t.title || '').trim()) body.title = title;
  if (brief !== String(t.brief || '').trim()) body.brief = brief;
  const criteria = readCriteria();
  if (!t.workflow_step_run_id && sigOf(criteria) !== sigOf(t.criteria || [])) body.criteria = criteria;
  if (doneWhen !== String(t.done_when || '').trim()) body.done_when = doneWhen || null;
  if (agent !== (t.agent_id || '')) body.agent = agent || null;
  if (priority !== (t.priority || 'p2')) body.priority = priority;
  if (tool !== (t.tool || '')) body.tool = tool || null;
  if ($('#nw-worker-tools').checked !== !!t.requires_worker_tools) body.requires_worker_tools = $('#nw-worker-tools').checked;
  if (model !== String(t.model || '').trim()) body.model = model || null;
  if (permissions !== (t.permissions || '')) body.permissions = permissions || null;
  if (!Object.keys(body).length) { dlg.close(); toast('Nothing changed.', 'info'); return; }
  const res = await act(btn, () => api('POST', `/api/missions/${enc(t.id)}`, body), (r) => `${r.task?.code || code} saved`,
    (err) => { if (err.code === 'TASK_STARTED') { dlg.close(); pollSoon(); } });
  if (!res) return;
  if (res.task) ui.taskCache.set(String(res.task.id), res.task);
  clearComposer(f.elements.namedItem('brief'));
  dlg.close();
  // The mission dialog underneath shows the saved mission, not the one it read before the edit.
  if (ui.taskOpen === String(t.id) && $('#dlg-task').open) { taskView.lastLoad = 0; loadTaskDetail(); }
  if (route.view === 'agent') loadAgent(false);
}

export async function submitNew(mode, btn) {
  // Enter and programmatic submissions must recheck the current team and options.
  const f = composeForm();
  if (compose.task || $('.busy', f) || (compose.conversation && mode !== 'convo')) return;
  const reviewing = !compose.conversation && $('#nw-review').checked;
  const validation = updateCompose();
  const error = validation.error || (mode !== 'board' ? validation.startError : '');
  if (error || (reviewing && mode !== 'start')) {
    toast(error || 'Turn independent review off for this action.', 'error');
    return;
  }
  const brief = composeText(f.elements.namedItem('brief'));
  const doneWhen = formValue(f, 'done_when');
  const typed = formValue(f, 'workspace');
  const agentId = f.elements.namedItem('agent').value;
  const agent = agentById(agentId);
  const workspace = typed || wsPath(agent?.project);
  if (!brief) { f.elements.namedItem('brief').focus(); toast('Say what should get done.', 'error'); return; }
  if (!workspace) {
    $('#nw-project').open = true;
    f.elements.namedItem('workspace').focus();
    toast('Choose the project folder.', 'error');
    return;
  }
  const extra = {};
  if (agentId) extra.agent = agentId;
  const tool = f.elements.namedItem('tool').value;
  if (tool) extra.tool = tool;
  if ($('#nw-worker-tools').checked) extra.requires_worker_tools = true;
  const picker = composePicker();
  if (picker.incomplete) { $('#nw-more').open = true; picker.querySelector('input')?.focus(); toast('Enter a model ID, or pick another model.', 'error'); return; }
  if (mode === 'start' && !picker.ok) { $('#nw-more').open = true; picker.querySelector('select').focus(); toast('Choose a model that is set up, or pick another.', 'error'); return; }
  const model = picker.value;
  if (model) extra.model = model;
  const permissions = f.elements.namedItem('permissions').value;
  if (permissions) extra.permissions = permissions;
  const generation = auth.generation;
  const dlg = $('#dlg-new');
  const submitted = {
    draftKey: composeDraftKey(), refsKey: composeRefsKey(), revision: 0,
    hash: location.hash, project: activeProject(), dialogOpen: dlg.open,
  };
  submitted.revision = composeRevision(submitted.draftKey);
  const ownsSubmission = () => compose.task === null && composeDraftKey() === submitted.draftKey && composeRefsKey() === submitted.refsKey;
  const submitError = (err) => { if (ownsSubmission()) composerError(f.elements.namedItem('brief'), err); };
  let res;
  if (reviewing) {
    const body = { brief, workspace, agent: agentId, reviewer: $('#nw-reviewer').value };
    if (doneWhen) body.done_when = doneWhen;
    // Keep the same request across an uncertain response, including a reopened draft.
    const key = sigOf(body);
    if (compose.reviewRetry?.key !== key) compose.reviewRetry = { key, id: crypto.randomUUID() };
    body.request_id = compose.reviewRetry.id;
    saveCompose();
    submitted.revision = composeRevision(submitted.draftKey);
    res = await act(btn, async () => {
      const result = await api('POST', '/api/reviewed-missions', body);
      if (!result?.run?.id) throw new ApiError(0, 'unreachable', 'Missing run details. Retry this mission.');
      return result;
    }, 'Review workflow started', submitError);
  } else if (mode === 'convo') {
    res = await act(btn, () => api('POST', '/api/sessions', { prompt: brief, workspace, ...extra }), 'Conversation started', submitError);
  } else {
    const task = { brief, workspace, auto: mode === 'start', ...extra };
    const criteria = readCriteria();
    if (criteria.length) task.criteria = criteria;
    if (doneWhen) task.done_when = doneWhen;
    const priority = f.elements.namedItem('priority').value;
    if (PRIORITIES.includes(priority) && priority !== 'p2') task.priority = priority;
    if (hasEngineering(agent) && f.elements.namedItem('worktree').checked) task.isolation = 'worktree';
    res = await act(btn, () => api('POST', '/api/tasks', task), (r) => {
      const code = r.task?.code || 'The mission';
      const who = agentLabel(r.task) || agent?.name || 'Its agent';
      if (mode !== 'start') return `${code} added to the board`;
      return r.task?.owner_session ? `${code} started: ${who} is on it` : `${code} queued; ${who} starts as soon as a slot is free`;
    }, submitError);
  }
  if (generation !== auth.generation) return;
  if (!res) {
    updateCompose();
    if (route.view === 'home') renderHomeBrief();
    return;
  }
  const owned = ownsSubmission();
  // A hidden Home form can still own the draft after the operator leaves it.
  // Check the initiating surface separately, before cleanup can close the dialog.
  const canNavigate = owned && location.hash === submitted.hash
    && activeProject() === submitted.project && dlg.open === submitted.dialogOpen;
  if (owned && typed) ls.set(K.workspace, typed);
  if (owned) compose.reviewRetry = null;
  // Home stays editable during a send. Don't discard text entered after submitting,
  // and never let a late response edit another draft or the form showing it.
  if (submitted.revision === composeRevision(submitted.draftKey)) {
    ls.del(submitted.draftKey);
    if (owned) {
      clearComposer(f.elements.namedItem('brief'));
      f.reset();
    } else clearComposerRefs(submitted.refsKey);
  } else if (owned) saveCompose();
  if (owned) {
    if (dlg.open) dlg.close();
    else {
      delete $('#home-brief').dataset.scope;
      if (route.view === 'home') renderHomeBrief();
    }
  }
  // act re-enables its button in finally, so restore validation for the draft shown now.
  updateCompose();
  if (canNavigate && reviewing) location.hash = `#/workflow-run/${enc(res.run.id)}`;
  if (canNavigate && mode === 'convo' && res.session?.id) location.hash = `#/session/${enc(res.session.id)}`;
}

function saveAsRoutine() {
  if (compose.task || compose.conversation || $('#nw-start').classList.contains('busy') || $('#nw-board').classList.contains('busy') || $('#nw-convo').classList.contains('busy')) return;
  const f = composeForm();
  const picker = composePicker();
  const unsupported = [
    $('#nw-review').checked && 'independent review',
    $('#nw-worktree').checked && 'workspace isolation',
    f.elements.namedItem('tool').value && 'CLI override',
    f.elements.namedItem('permissions').value && 'permissions override',
    $('#nw-worker-tools').checked && 'required Krino tools',
    readCriteria(false).length && 'acceptance criteria',
  ].filter(Boolean);
  if (unsupported.length || picker.incomplete) {
    const message = unsupported.length
      ? `Routines cannot preserve ${unsupported.join(', ')}. Your mission draft is unchanged. Change these settings explicitly before saving as a routine.`
      : 'Finish choosing the model before saving as a routine. Your mission draft is unchanged.';
    composerError(f.elements.namedItem('brief'), null, message);
    return;
  }
  const previousError = $('[data-composer-error="nw-brief"]');
  if (previousError && /^(Routines cannot preserve|Finish choosing the model before saving as a routine)/.test(previousError.textContent)) {
    previousError.textContent = '';
    previousError.hidden = true;
  }
  saveCompose();
  const agent = f.elements.namedItem('agent').value;
  const workspace = formValue(f, 'workspace') || wsPath(agentById(agent)?.project);
  const brief = composeText(f.elements.namedItem('brief'));
  // New missions derive their title from the first line when no title is entered.
  const title = formValue(f, 'title') || truncate(firstLine(brief), 100);
  const mission = {
    title, brief, done_when: formValue(f, 'done_when'), priority: formValue(f, 'priority'),
  };
  if (picker.value) mission.model = picker.value;
  routineEditor(null, workspace, { agent, name: title, mission });
}

export function setupNewWork() {
  const f = composeForm();
  $('#btn-new').addEventListener('click', () => openNewWork());
  $('#home-write').addEventListener('click', () => $('#nw-brief').focus());
  f.addEventListener('input', () => { saveCompose(); updateCompose(); });
  f.addEventListener('change', () => { saveCompose(); updateCompose(); });
  f.addEventListener('submit', (e) => {
    e.preventDefault();
    if (compose.task) saveEdit($('#nw-save'));
    else if (compose.conversation) submitNew('convo', $('#nw-convo'));
    // The visible primary carries the progress state whichever action it performs.
    else submitNew(homeAction(), $('#nw-start'));
  });
  $('#nw-save').addEventListener('click', () => saveEdit($('#nw-save')));
  $('#dlg-new').addEventListener('close', () => {
    if (route.view === 'home' && !store.authFailed) renderHomeBrief();
    else if (compose.task) setComposeMode(null);
  });
  $('#nw-routine').addEventListener('click', saveAsRoutine);
  $('#nw-board').addEventListener('click', () => submitNew('board', $('#nw-board')));
  $('#nw-convo').addEventListener('click', () => submitNew('convo', $('#nw-convo')));
  $('#nw-brief').addEventListener('keydown', (e) => { if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); f.requestSubmit(); } });
}

// ---------- mission details ----------

export const taskView = { id: null, detail: null, loading: false, error: null, seq: 0, lastLoad: 0 };

export function openTask(id) {
  if (id == null) return;
  if (taskView.id !== String(id)) {
    taskView.seq++;
    Object.assign(taskView, { id: String(id), detail: null, loading: false, error: null, lastLoad: 0 });
  }
  ui.taskOpen = String(id);
  $('#task-body').dataset.sig = '';
  const dlg = $('#dlg-task');
  if (!dlg.open) dlg.showModal();
  loadTaskDetail();
  renderTaskDialog();
}

export async function loadTaskDetail() {
  const id = ui.taskOpen;
  if (!id || taskView.loading || store.authFailed) return;
  const seq = ++taskView.seq;
  taskView.loading = true;
  try {
    const data = await api('GET', `/api/tasks/${enc(id)}`);
    if (seq !== taskView.seq || ui.taskOpen !== id) return;
    taskView.detail = data;
    taskView.error = null;
    if (data.task) ui.taskCache.set(String(data.task.id), data.task);
    for (const child of data.subtasks || []) if (child && typeof child === 'object') ui.taskCache.set(String(child.id), child);
  } catch (err) {
    if (seq === taskView.seq && ui.taskOpen === id) taskView.error = err;
  } finally {
    if (seq === taskView.seq && ui.taskOpen === id) {
      taskView.loading = false;
      taskView.lastLoad = Date.now();
      renderTaskDialog();
    }
  }
}

export function taskBranches(root) {
  const byId = new Map([...ui.taskCache.values(), ...(desk().tasks || []), ...(taskView.detail?.subtasks || []).filter((t) => t && typeof t === 'object')]
    .map((t) => [String(t.id), t]));
  byId.set(String(root.id), root);
  const byParent = new Map();
  for (const t of byId.values()) {
    if (t.parent_id == null) continue;
    const key = String(t.parent_id);
    if (!byParent.has(key)) byParent.set(key, []);
    byParent.get(key).push(t.id);
  }
  const seen = new Set([String(root.id)]);
  const children = (parent) => {
    const ids = new Set([...(parent.subtasks || []).map((t) => String(t?.id ?? t)), ...(byParent.get(String(parent.id)) || []).map(String)]);
    const nodes = [];
    for (const id of ids) {
      if (seen.has(id)) continue;
      seen.add(id);
      const task = byId.get(id);
      nodes.push({ id, task, children: task ? children(task) : [] });
    }
    return nodes;
  };
  return children(root);
}

export function taskTree(branches) {
  return h('ul', { class: 'mission-tree' }, branches.map((branch) => h('li', null,
    h('div', { class: 'task-links' }, taskRef(branch.id), branch.task ? agentChip(branch.task.agent_id, agentLabel(branch.task)) : null),
    branch.children.length ? taskTree(branch.children) : null)));
}

export function branchCount(branches) {
  return branches.reduce((n, branch) => n + 1 + branchCount(branch.children), 0);
}

function taskSection(label, kids, cls = '') {
  return h('section', { class: `task-sec ${cls}` }, h('h3', { class: 'lbl' }, label), kids);
}

// Per-mission usage (#23): recorded totals only. Missing provider
// figures and unknown rates read as unknown, never zero; a limit hit
// shows its reason with the mission totals.
function missionUsageBlock(t) {
  const u = t.usage;
  if (!u) return null;
  const unknown = 'unknown';
  const tokens = u.tokens || {};
  const tokenText = tokens.input_tokens != null && tokens.output_tokens != null
    ? `${tokens.input_tokens} input / ${tokens.output_tokens} output`
    : tokens.reported_input_tokens != null || tokens.reported_output_tokens != null
      ? `${unknown} (${tokens.reported_input_tokens ?? unknown} input / ${tokens.reported_output_tokens ?? unknown} output reported, reports missing counts: ${tokens.missing_events})`
      : unknown;
  const cost = u.estimated_cost || {};
  const costText = cost.amount_micro_usd != null
    ? `$${(cost.amount_micro_usd / 1e6).toFixed(6)} estimated`
    : cost.unknown_rate_models?.length
      ? `${unknown} (no known rate for ${cost.unknown_rate_models.join(', ')})`
      : unknown;
  const rows = [
    ['Attempts', `${u.attempts} (${u.retries} retries)`],
    ['Elapsed', u.elapsed_ms != null ? `${(u.elapsed_ms / 1000).toFixed(1)} s` : unknown],
    ['Model', u.models?.length ? u.models.join(', ') : unknown],
    ['Tokens', tokenText],
    ['Estimated cost', costText],
    ['Automatic message wakes', `${u.messages.used} of ${u.messages.limit}`],
  ];
  const hits = (u.limit_hits || []).map((reason) => h('p', { class: 'hint hint-warn', role: 'status' }, reason));
  return h('div', null,
    h('ul', { class: 'step-facts' }, rows.map(([label, value]) => h('li', null, `${label}: `, h('strong', null, String(value))))),
    hits.length ? hits : null);
}

// What a finished mission reported: its route and typed references, always as inert text. A mission
// bound to a workflow step shows that step's refs, with the local preview only for its latest attempt.
function boundStep(t) {
  if (t.workflow_step_run_id == null) return null;
  for (const run of desk().workflow_runs || []) {
    const step = (run.steps || []).find((s) => s.id === t.workflow_step_run_id);
    if (step) return { run, step };
  }
  return null;
}

function missionDeliverables(t, bound) {
  const refs = Array.isArray(bound?.step.refs) && bound.step.refs.length ? bound.step.refs : Array.isArray(t.refs) ? t.refs : [];
  if (!refs.length) return null;
  const current = bound && latestAttempt(bound.run, bound.step.step_key)?.id === bound.step.id;
  const fromStep = bound && refs === bound.step.refs;
  return h('ul', { class: 'step-refs' }, refs.map((r, i) => h('li', null,
    h('strong', null, r.label || r.kind), ' · ', h('span', { class: 'mono' }, String(r.value)),
    fromStep && canPreviewRef(r, bound.step, current, i) ? [' ', refPreviewControls(bound.run.id, bound.step, i, r)] : null)));
}

export function taskRef(id) {
  const t = taskById(id);
  const code = t?.code || `T-${id}`;
  return h('button', { type: 'button', class: 'linkish chip', onclick: () => openTask(id), title: t?.title || code },
    h('span', { class: 'tchip-code' }, code), t?.title ? truncate(t.title, 48) : '', t ? h('span', { class: 'faint' }, ` · ${t.status}`) : '');
}

export function handoffBlock(hv) {
  if (!hv) return null;
  if (typeof hv === 'string') return md(hv);
  return h('div', { class: 'md' },
    hv.summary ? h('p', null, inline(String(hv.summary))) : null,
    hv.next_action ? h('p', null, h('strong', null, 'Next: '), inline(String(hv.next_action))) : null,
    !hv.summary && !hv.next_action ? h('pre', { class: 'pre' }, prettyJson(hv)) : null);
}

export const taskStatusLabel = (t) => STATUS[taskStatusKind(t)];
export const ORIGIN_LABEL = { operator: 'From you', agent: 'Delegated by an agent', schedule: 'From a schedule' };

// A person-owned task is never dispatched to an agent: the person does
// the work and saves the result here, which settles the task (and its
// workflow step) through the complete-human endpoint.
export const isHumanTask = (t) => t?.owner_kind === 'person';
export const humanTaskOpen = (t) => isHumanTask(t) && !t.reviewed && !['done', 'cancelled'].includes(t.status);
export const humanAssignee = (t) => t?.assigned_to || 'a person';

export function humanTaskForm(t, onDone) {
  const code = t.code || `T-${t.id}`;
  const dk = `human:${t.id}:result`;
  const schema = t.output_schema && typeof t.output_schema === 'object' ? t.output_schema : null;
  const ta = h('textarea', {
    rows: 4, value: getDraft(dk) || '', 'aria-label': `Result for ${code}`,
    placeholder: schema ? 'Write the result as JSON, in the shape shown below.' : 'What did you do? Write the result here.',
  });
  ta.addEventListener('input', () => setDraft(dk, ta.value));
  ta.addEventListener('keydown', (e) => { if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); form.requestSubmit(); } });
  const error = h('p', { class: 'hint hint-warn human-task-error', role: 'status', hidden: true });
  const save = h('button', { type: 'submit', class: 'btn btn-primary btn-sm' }, icon('check'), 'Save & complete');
  const form = h('form', { class: 'inline-form human-task-form', novalidate: true },
    h('p', { class: 'hint' }, `Assigned to ${humanAssignee(t)} — no agent will run this. Do the work, then save the result to complete it.`),
    t.due_at ? h('p', { class: 'hint' }, 'Due ', timeEl(t.due_at)) : null,
    h('label', { class: 'field' }, h('span', null, 'Your result'), ta),
    schema ? details(`human-schema:${t.id}`, true, 'human-task-schema', 'Expected result shape',
      h('div', null, h('pre', { class: 'pre' }, prettyJson(schema)),
        h('p', { class: 'hint' }, 'The result is checked against this shape when you save.'))) : null,
    error,
    h('div', { class: 'form-actions' }, save));
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const result = ta.value.trim();
    if (!result) {
      error.textContent = 'Write the result first, then save.';
      error.hidden = false;
      ta.focus();
      return;
    }
    error.hidden = true;
    const res = await act(save, () => api('POST', `/api/tasks/${enc(t.id)}/complete-human`, { result }),
      `${code} completed`, (err) => { error.textContent = err.message || 'Could not save the result.'; error.hidden = false; });
    if (res) { setDraft(dk, null); onDone?.(res); }
  });
  return form;
}

export function renderTaskDialog() {
  const dlg = $('#dlg-task');
  const body = $('#task-body');
  if (ui.taskOpen == null) return;
  if (!taskView.loading && Date.now() - taskView.lastLoad > 5000) loadTaskDetail();
  const live = taskById(ui.taskOpen);
  const fetched = taskView.detail?.task;
  const t = fetched && (!live || (toMs(fetched.updated_at) || 0) >= (toMs(live.updated_at) || 0)) ? fetched : live;
  if (!t) {
    if (dlg.open && setSig(body, sigOf('missing', taskView.error?.message))) {
      body.replaceChildren(h('div', { class: 'dialog-head' }, h('h2', { id: 'task-title' }, taskView.error ? 'Mission unavailable' : 'Mission'), closeX()),
        taskView.error ? h('p', { class: 'muted' }, taskView.error.message) : loadingEl('Loading mission…'));
    }
    return;
  }
  const branches = taskBranches(t);
  const bound = boundStep(t);
  const owner = sessionById(t.owner_session);
  const needs = desk().needs_you || (desk().grouped_needs || []).flatMap((g) => g.items || []);
  const pending = needs.find((n) => String(n.task_id) === String(t.id) && ['review', 'blocked_mission'].includes(n.kind));
  const rk = `dlg:${t.id}`;
  const reOpen = ui.reassignOpen.has(rk);
  const sig = sigOf(t, branches, bound && [bound.run.id, bound.step.id, bound.step.attempt, bound.step.status, bound.step.refs, bound.step.ref_preview,
    latestAttempt(bound.run, bound.step.step_key)?.id], taskView.detail?.evidence, taskView.detail?.messages, !!taskView.detail, taskView.error?.message, (t.waiting_on || []).map((id) => taskById(id)?.status), taskById(t.parent_id)?.title, sessionName(t.owner_session),
     reOpen, reOpen ? missionAgents().map((a) => [a.id, a.name, a.role]) : null,
     pending?.kind, owner && [activityText(owner), owner.activity_at, owner.tool, owner.model, owner.permissions]);
  if (body.dataset.sig === sig || busy(body)) return;
  body.dataset.sig = sig;
  const code = t.code || `T-${t.id}`;
  const facts = [statusPill(taskStatusKind(t))];
  const agent = agentLabel(t);
  if (isHumanTask(t)) facts.push(h('span', { class: 'chip', title: 'Owned by a person, not an agent' }, icon('user', 'ico-xs'), `Assigned to ${humanAssignee(t)}`));
  else if (agent) facts.push(agentChip(t.agent_id, agent));
  else if (isQueued(t)) facts.push(h('span', { class: 'chip chip-outline', title: 'It runs as whichever agent is the default when it starts' }, icon('bot', 'ico-xs'), 'Default agent'));
  if (t.workspace) facts.push(h('span', { class: 'chip', title: wsPath(t.workspace) }, icon('folder', 'ico-xs'), wsName(t.workspace)));
  if (t.owner_session) facts.push(h('a', { class: 'chip', href: `#/session/${enc(t.owner_session)}`, title: 'Open its conversation' }, icon('message', 'ico-xs'), h('span', { class: 'chip-text' }, truncate(t.owner_name || sessionName(t.owner_session) || 'Conversation', 48))));
  if (priLabel(t.priority)) facts.push(priLabel(t.priority));
  const result = t.result || (t.status === 'blocked' ? t.note : '');
  const resultLabel = t.outcome === 'partial' ? 'Partial result' : t.status === 'blocked' && result ? 'Blocked' : '';
  const kids = [
    h('div', { class: 'task-title-row' }, h('span', { class: 'chip chip-code' }, code), h('h2', { id: 'task-title' }, t.title || 'Untitled mission'), closeX()),
    h('div', { class: 'task-facts' }, facts),
    taskSection('Outcome', [
      resultLabel ? h('p', { class: 'hint' }, resultLabel) : null,
      result ? expandable(md(result), `tresult:${t.id}`, isLong(result, 14, 1400)) : h('p', { class: 'hint' }, 'No result reported yet.'),
    ], 'mission-outcome'),
  ];
  const acceptance = acceptanceNote(t);
  if (acceptance) kids.push(taskSection('Acceptance', acceptance, 'mission-acceptance'));
  const decision = pending?.kind === 'review' ? 'Your review is needed.'
    : pending?.kind === 'blocked_mission' ? 'This mission needs your help to continue.'
    : t.acceptance?.accepted && !isHumanTask(t) && !t.workflow_step_run_id ? 'Mission accepted.'
    : t.status === 'cancelled' ? 'Mission cancelled.' : '';
  if (decision || bound) kids.push(taskSection('Decision', [
    decision ? h('p', null, decision, pending ? [' ', h('a', { href: '#/inbox' }, 'Open Inbox')] : null) : null,
    bound ? h('a', { href: `#/workflow-run/${enc(bound.run.id)}` }, fixedReviewTeam(t) ? 'Open reviewed mission' : 'Open workflow run') : null,
  ]));
  if (t.criteria?.length && !t.workflow_step_run_id) {
    const receipt = sigOf(auth.generation, t.id, t.completed_at, t.latest_verdict?.id);
    if (taskView.criterionReceipt !== receipt) {
      taskView.criterionReceipt = receipt;
      taskView.criterionChoices = new Map();
    }
    kids.push(taskSection('Acceptance criteria', criterionPanel(t, taskView.detail, taskView.criterionChoices, () => {
      if (ui.taskOpen !== String(t.id)) return;
      document.activeElement?.blur();
      body.dataset.sig = '';
      loadTaskDetail();
    })));
  }
  if (humanTaskOpen(t)) kids.push(taskSection('Your task', humanTaskForm(t, () => {
    taskView.detail = null; taskView.lastLoad = 0; body.dataset.sig = ''; loadTaskDetail(); renderTaskDialog();
  })));
  const deliverables = missionDeliverables(t, bound);
  if (deliverables || t.result) kids.push(taskSection('Deliverables', deliverables || h('p', { class: 'hint' }, 'No deliverables reported.')));
  const thread = h('div', { class: 'feed message-thread task-thread' });
  if (taskView.detail) renderMailFeed(thread, taskView.detail.messages || [], 'No direct messages in this mission’s team yet.', true);
  else if (!taskView.error) thread.appendChild(loadingEl('Loading team messages…'));
  if (taskView.error) thread.prepend(h('p', { class: 'hint hint-warn', role: 'status' }, `Couldn’t load the team thread: ${taskView.error.message}`),
    h('button', { type: 'button', class: 'btn btn-sm', onclick: loadTaskDetail }, 'Try again'));
  kids.push(taskSection('Activity', [
    t.completed_at ? h('p', { class: 'hint' }, t.completed_by ? `Completed by ${t.completed_by} · ` : 'Result recorded · ', timeEl(t.completed_at)) : null,
    owner && t.status === 'active' ? h('p', { class: 'hint' }, activityText(owner), ' ', timeEl(owner.activity_at)) : null,
    t.note && t.note !== result ? taskSection(t.status === 'blocked' ? 'Blocker' : 'Latest note', md(t.note)) : null,
    t.handoff ? taskSection('Handoff', handoffBlock(t.handoff)) : null,
    taskSection('Team messages', thread),
  ], 'mission-activity'));
  if (t.parent_id != null) kids.push(taskSection('Part of', h('div', { class: 'task-links' }, taskRef(t.parent_id))));
  if (Array.isArray(t.waiting_on) && t.waiting_on.length) kids.push(taskSection('Waits on', h('div', { class: 'task-links' }, t.waiting_on.map(taskRef))));
  if (branches.length) kids.push(taskSection(`Sub-missions (${branchCount(branches)})`, taskTree(branches)));
  if (t.brief || t.done_when) kids.push(details(`task-brief:${t.id}`, !result, 'more', 'Mission brief', h('div', { class: 'more-body stack' },
    t.brief ? taskSection('Brief', expandable(md(t.brief), `tbrief:${t.id}`, isLong(t.brief, 14, 1400))) : null,
    t.done_when ? taskSection('Goal', h('div', { class: 'md' }, h('p', null, inline(String(t.done_when))))) : null)));
  const tool = owner?.tool || t.tool, model = owner?.model || t.model, permissions = owner?.permissions || t.permissions;
  const usage = missionUsageBlock(t);
  kids.push(technicalDetails('Technical details', h('div', { class: 'stack' },
    h('p', { class: 'hint' }, [
      !isHumanTask(t) ? t.auto ? 'Starts automatically' : 'Manual start' : '',
      ORIGIN_LABEL[t.origin], t.isolation === 'worktree' ? 'Own worktree' : t.isolation,
      tool ? toolLabel(tool) : '', model, permissions ? permLabel(permissions) : '',
    ].filter(Boolean).join(' · ')),
    t.workspace ? h('p', { class: 'mono' }, wsPath(t.workspace)) : null,
    bound ? h('p', { class: 'mono' }, `Run ${bound.run.id} · step ${bound.step.step_key} · step ID ${bound.step.id} · attempt ${bound.step.attempt}`) : null,
    !bound && t.workflow_step_run_id != null ? h('p', { class: 'mono' }, `Step ID ${t.workflow_step_run_id}`) : null,
    t.route ? h('p', { class: 'muted' }, `Route: ${t.route}`) : null,
    t.updated_at ? h('p', { class: 'hint' }, 'Updated ', timeEl(t.updated_at)) : null,
    usage ? taskSection('Usage', usage) : null), `task-technical:${t.id}`));
  const actions = [];
  const taskAct = (label, action, iconName, cls = 'btn btn-sm', ok) => {
    const b = h('button', { type: 'button', class: cls }, iconName ? icon(iconName) : null, label);
    b.addEventListener('click', () => act(b, () => api('POST', `/api/tasks/${enc(t.id)}/action`, { action }), ok));
    return b;
  };
  if (!isHumanTask(t) && (t.status === 'open' || (t.status === 'blocked' && !t.auto)) && !t.owner_session) actions.push(taskAct('Start', 'start', 'play', 'btn btn-primary btn-sm', `${code} starting`));
  if (isQueued(t) && !isHumanTask(t)) actions.push(h('button', { type: 'button', class: 'btn btn-sm', title: 'Change it before an agent takes it', onclick: () => openEditMission(t.id) }, icon('edit'), 'Edit'));
  if (['done', 'cancelled', 'blocked'].includes(t.status)) actions.push(reopenControl(t, `${code} reopened`));
  if (t.status === 'blocked') actions.push(h('button', { type: 'button', class: 'btn btn-sm', onclick: () => {
    const recovery = m4Dialog('mission-recovery', 'Mission recovery');
    if (recovery) recovery.append(h('h2', null, `Recover ${code}`), closeX(), blockedRecoveryForm(t));
  } }, 'Change workspace / Grant dir'));
  if (t.owner_session) actions.push(h('a', { class: 'btn btn-sm', href: `#/session/${enc(t.owner_session)}` }, 'Open conversation'));
  if (t.status !== 'cancelled' && !isHumanTask(t) && !fixedReviewTeam(t)) {
    const rb = h('button', { type: 'button', class: 'btn btn-sm', 'aria-expanded': String(reOpen), title: 'Give this mission to another agent' }, icon('bot'), 'Reassign…');
    rb.addEventListener('click', () => {
      if (reOpen) ui.reassignOpen.delete(rk); else ui.reassignOpen.add(rk);
      body.dataset.sig = '';
      renderTaskDialog();
      if (!reOpen) requestAnimationFrame(() => $('#task-body .reassign-form select')?.focus());
    });
    actions.push(rb);
  }
  if (['open', 'active', 'blocked'].includes(t.status)) {
    actions.push(confirmBtn({
      key: `cancel:${t.id}`, cls: 'btn btn-sm btn-danger', label: 'Cancel mission', armedLabel: 'Confirm cancel', iconName: 'x',
      title: 'Also cancel its sub-missions and stop their launched conversations',
      run: (b) => act(b, () => cancelMissionRequest(t.id), `${code} cancelled`),
    }));
  }
  if (actions.length) kids.push(h('div', { class: 'dialog-foot' }, actions));
  if (reOpen && !fixedReviewTeam(t)) {
    kids.push(reassignForm(t, {
      onCancel: () => { ui.reassignOpen.delete(rk); body.dataset.sig = ''; renderTaskDialog(); },
      onDone: () => { ui.reassignOpen.delete(rk); document.activeElement?.blur(); body.dataset.sig = ''; renderTaskDialog(); },
    }));
  }
  body.replaceChildren(...kids);
}

export function closeX() {
  return h('button', { type: 'button', class: 'icon-btn', 'aria-label': 'Close', onclick: (e) => e.currentTarget.closest('dialog')?.close() }, icon('x'));
}
