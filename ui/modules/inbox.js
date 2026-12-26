import { $, names as personal, assistantName, ApiError, act, add, cancelMissionRequest, agentById, agentChip, agentLabel, api, assistantSessionId, byName, clearDrafts, confirmBtn, deliveryText, desk, details, duration, enc, expandable, expanded, firstLine, focusVisible, getDraft, h, icon, inProject, inline, isAssistantSession, isDefaultAgent, isLong, md, messageBudgetMission, missionAgents, needTag, normPath, permLabel, plural, pollSoon, reconcile, render, runtimeList, safeUrl, sessionById, sessionName, sessionProject, setDraft, sigOf, taskById, taskCode, technicalDetails, timeEl, toast, ui, wsName, wsPath } from './core.js';
import { serverNow, toMs, truncate } from './core.js';
import { COPY } from './copy.js';
import { composeText, enhanceMessageInput, inboxDraftKey, sendWithUndo } from './composer.js';
import { loadDetail, sv } from './session.js';
import { WRITEBACK_WORDS, conflictDetails, retryNote, retryWriteback } from './item.js';
import { loadProject } from './views.js';
import { activityText, automationAction, automationBusy, fixedReviewTeam, formValue, humanTaskForm, mailItem, openTask, routineControls, sortedMail, taskRef, workflows } from './work.js';

// ---------- needs you ----------

export const KIND_ORDER = { human_task: 0, approval: 0, workflow_gate: 0, intent_verification: 0, blocked_mission: 0, tracker_failed: 0, watch_budget: 0, questions: 0, settled: 1, attention: 2, message_budget: 3, stalled: 4, review: 5 };

export function needKind(n) {
  if (n.kind) return n.kind;
  if (Array.isArray(n.questions)) return 'questions';
  if (n.set_id && n.brief !== undefined) return 'settled';
  if (n.reason) return 'stalled';
  if (n.task_id != null) return 'review';
  return 'attention';
}

// Message wake and assistant check-in limits fold into their own section instead of the main list.
export const isLimit = (n) => ['message_budget', 'watch_budget'].includes(needKind(n)); // copy-lint: technical

export const INBOX_FILTERS = [
  { id: 'all', label: 'All', kinds: null },
  { id: 'questions', label: 'Questions', kinds: ['questions'] },
  { id: 'decisions', label: 'Reviews', kinds: ['settled', 'workflow_gate', 'intent_verification', 'review', 'human_task'] }, // copy-lint: technical
  { id: 'access', label: 'Access', kinds: ['approval'] },
  { id: 'problems', label: 'Problems', kinds: ['stalled', 'blocked_mission', 'routine_paused', 'tracker_failed'] },
];

export function inFilter(n, id) {
  const kinds = INBOX_FILTERS.find((f) => f.id === id)?.kinds;
  return !kinds || kinds.includes(needKind(n));
}

// A short fingerprint of a text, for keys (not for security).
export function fingerprint(s) {
  const str = String(s ?? '');
  let hash = 5381;
  for (let i = 0; i < str.length; i++) hash = ((hash << 5) + hash + str.charCodeAt(i)) | 0;
  return (hash >>> 0).toString(36);
}

export function needKey(n) {
  switch (n.kind) {
    case 'questions': return `questions:${n.set_id}:${n.round ?? 1}`;
    case 'settled': return `settled:${n.set_id}`;
    // Keyed by the result too: after a follow-up or a reassignment the same mission reports a new
    // result, which needs its own review even though an earlier one was acknowledged.
    case 'review': return `review:${n.task_id}:${n.review_identity || `${taskById(n.task_id)?.completed_at || ''}:${fingerprint(n.result)}`}`;
    case 'message_budget': return `message_budget:${n.session_id}:${n.scope || ''}:${n.decision_id || ''}:${n.used}:${n.limit}:${n.message_count ?? (n.messages || []).length}:${(n.messages || []).map((m) => m.id).join(',')}`; // copy-lint: technical
    case 'routine_paused': return `routine_paused:${n.routine_id}:${n.revision}`;
    case 'approval': return `approval:${n.approval_id || n.id}:${n.decision_id}`;
    case 'workflow_gate': return `workflow_gate:${n.run_id}:${n.step_key}:${n.decision_id}`; // copy-lint: technical
    case 'watch_budget': return `watch_budget:${n.session_id}:${n.decision_id}`; // copy-lint: technical
    case 'intent_verification': return `intent_verification:${n.run_id}:${n.intent_key}`; // copy-lint: technical
    case 'blocked_mission': return `blocked_mission:${n.task_id}:${fingerprint(n.reason)}`;
    case 'human_task': return `human_task:${n.task_id}`; // copy-lint: technical
    case 'tracker_failed': return `tracker_failed:${n.task_id}:${n.acceptance_id}`;
    case 'attention': return `attention:${n.session_id}:${n.attention_generation || ''}:${fingerprint(`${n.message || ''}\n${n.url || ''}`)}`;
    default: return `${n.kind}:${n.session_id}`;
  }
}

// A review's Accept blockers live on its grouped projection, never on the flat needs_you card. The
// match is the review's own key, so another decision's blockers are never applied; no match means no lock.
export function acceptBlockers(n, key = needKey(n)) {
  const own = Array.isArray(n.accept_blocked_by) ? n.accept_blocked_by : [];
  const groups = desk().grouped_needs;
  if (!Array.isArray(groups)) return own;
  for (const g of groups) {
    for (const item of g.items || []) {
      if (item.task_id === n.task_id && needKind(item) === 'review' && needKey({ ...item, kind: 'review' }) === key) {
        return Array.isArray(item.accept_blocked_by) ? item.accept_blocked_by : [];
      }
    }
  }
  return own;
}

function reviewedGateMission(n) {
  if (n.kind !== 'workflow_gate' || n.step_key !== 'decision') return null;
  return (desk().tasks || []).find((t) => t.reviewed_mission?.run_id === n.run_id)?.reviewed_mission || null;
}

const requestedProject = (n) => n.workspace_id == null ? null : (desk().workspaces || []).find((w) => w.id === n.workspace_id);
// The server names every card's project (project_id). When it does, that project is the card's only
// project; the paths below are the fallback for cards that carry none.
const namedProject = (n) => n.project_id == null ? null : (desk().workspaces || []).find((w) => w.id === n.project_id);
const legacyFolder = (n) => (n.kind === 'approval' ? requestedProject(n)?.path : null)
  || wsPath(taskById(n.task_id)?.workspace) || wsPath(sessionProject(sessionById(n.session_id)))
  || requestedProject(n)?.path || '';
export const needFolder = (n) => namedProject(n)?.path || legacyFolder(n);

// Does this card belong to the project (a {id, path} or a folder path)? An explicit project_id decides alone,
// so a nested folder or another conversation's path never counts it twice. Cards without one match by path.
// A card whose folder is unknown stays in view unless `strict`.
export function needInProject(n, project, { strict = false } = {}) {
  const path = typeof project === 'string' ? project : project?.path;
  if (!path) return true;
  if (n.project_id != null) {
    const own = namedProject(n);
    return typeof project === 'object' && project.id != null ? n.project_id === project.id : !!own && normPath(own.path) === normPath(path);
  }
  const folder = legacyFolder(n);
  return folder ? inProject(folder, path) : !strict;
}
const approvalExpired = (n) => toMs(n.expires_at) <= serverNow();

// Keeps a group's checklist aligned with the cards that survive a scope filter; a checklist that
// does not line up with its cards is dropped rather than shown against the wrong ones.
export function scopeGroup(g, visible) {
  const all = g.items || [];
  const items = all.filter(visible);
  const aligned = Array.isArray(g.checklist) && g.checklist.length === all.length;
  const checklist = items.length === all.length ? g.checklist
    : aligned ? g.checklist.filter((_, i) => visible(all[i])) : [];
  return { ...g, items, checklist };
}

function needItem(n, inSession) {
  const key = needKey(n);
  const blockers = n.kind === 'review' ? acceptBlockers(n, key) : null;
  const tk = String(n.task_id);
  const s = sessionById(n.session_id);
  const t = n.task_id != null ? taskById(n.task_id) : null;
  const uiSig = [ui.done.get(key), ui.done.get(`replied:${key}`), ui.formOpen.get(key), ui.followOpen.has(tk), ui.reassignOpen.has(tk), ui.noteOpen.has(n.session_id), assistantSessionId(),
    ui.formOpen.get(key) === 'reassign' ? missionAgents().map((a) => [a.id, a.name]) : null, blockers];
  const approvalContext = n.kind === 'approval' ? [needFolder(n), wsName(needFolder(n)), approvalExpired(n)] : null;
  return { key, sig: sigOf(n, uiSig, approvalContext, reviewedGateMission(n)?.title, sessionProject(s), s?.agent_id, s?.agent_name, s?.draining, s?.quarantine_reason, t && [t.agent_id, t.agent_name, t.done_when, t.criteria, t.latest_verdict]), render: () => needCard(n, key, inSession) };
}

function sortedNeeds(needs) {
  return needs.map((n, i) => ({ n: { ...n, kind: needKind(n) }, i }))
    .sort((a, b) => ((KIND_ORDER[a.n.kind] ?? 9) - (KIND_ORDER[b.n.kind] ?? 9)) || a.i - b.i)
    .map(({ n }) => n);
}

export function renderNeedsInto(container, needs, empty, inSession = false, emptySig = 'empty') {
  const items = sortedNeeds(needs).map((n) => needItem(n, inSession));
  if (!items.length && empty) items.push({ key: 'empty', sig: emptySig, render: empty });
  reconcile(container, items);
}

// Grouped Inbox: a group of several cards is one ordered Action Required card; a lone card keeps
// its ordinary rendering. The server re-checks every action, so the grouping is advisory only.
export function renderGroupedInto(container, groups, empty, emptySig = 'empty') {
  const multi = new Map();
  const items = groups.flatMap((g) => {
    const cards = g.items.map((n) => ({ ...n, kind: needKind(n) }));
    if (cards.length === 1) return [needItem(cards[0], false)];
    const key = `group:${g.group_id}`;
    multi.set(key, { g, cards });
    return [{ key, sig: sigOf(g.group_id, g.code, g.title), render: () => groupShell(g) }];
  });
  if (!items.length && empty) items.push({ key: 'empty', sig: emptySig, render: empty });
  reconcile(container, items);
  for (const [key, { g, cards }] of multi) {
    const el = Array.from(container.children).find((c) => c.dataset.key === key);
    if (el) updateGroup(el, g, cards);
  }
}

function groupShell(g) {
  const title = [g.code, g.title].filter(Boolean).join(' · ') || 'Conversation';
  const head = h('div', { class: 'need-head group-head' }, h('span', { class: 'need-kind' }, icon('alert', 'ico-sm'), 'Needs you'), sepEl(), h('strong', null, title));
  return h('article', { class: 'card need need-group', 'aria-label': `Needs you: ${title}`, 'data-group': g.group_id },
    head, h('ol', { class: 'need-checklist' }), h('div', { class: 'stack group-items' }));
}

function updateGroup(el, g, cards) {
  const steps = (g.checklist || []).map((c) => h('li', null, h('span', { class: 'step-kind' }, needTag(c.kind)), ' ', c.label));
  const list = $('.need-checklist', el);
  const sig = sigOf(g.checklist);
  if (list.dataset.sig !== sig) { list.dataset.sig = sig; list.replaceChildren(...steps); }
  reconcile($('.group-items', el), cards.map((n) => needItem(n, false)));
}

// In the session view the header already offers Open terminal, Stop and Clear attention.
export function needCard(n, key, inSession) {
  const card = needCardBody(n, key, inSession);
  if (n.scope && card && !card.textContent.includes(n.scope)) {
    card.insertBefore(h('p', { class: 'need-scope' }, h('strong', null, 'What this allows: '), n.scope), card.children[1] || null);
  }
  return card;
}

function needCardBody(n, key, inSession) {
  switch (n.kind) {
    case 'approval': return approvalCard(n, key);
    case 'workflow_gate': return workflowGateCard(n, key);
    case 'intent_verification': return intentVerificationCard(n, key);
    case 'blocked_mission': return blockedMissionCard(n, key);
    case 'human_task': return humanTaskCard(n, key); // copy-lint: technical
    case 'watch_budget': return watchBudgetCard(n, key);
    case 'questions': return questionCard(n, key);
    case 'settled': return settledCard(n, key);
    case 'stalled': return stalledCard(n, inSession, key);
    case 'review': return reviewCard(n, key, inSession);
    case 'message_budget': return messageBudgetCard(n, key, inSession);
    case 'routine_paused': return routinePausedCard(n, key);
    case 'tracker_failed': return trackerFailedCard(n, key);
    default: return attentionCard(n, inSession, key);
  }
}

// #19: an external effect whose outcome was lost. The run stays
// paused until the operator verifies it; nothing retries on its own.
function intentVerificationCard(n, key) {
  const card = h('article', { class: 'card need need-intent-verification', 'aria-label': `Verify external effect ${n.step_key}` },
    needHead('alert', 'Verify external effect', n),
    h('h3', null, `${n.workflow || n.workflow_id} / ${n.step_key}`),
    h('a', { href: `#/workflow-run/${enc(n.run_id)}` }, 'Open workflow run'),
    h('p', null, n.prompt),
    technicalDetails('Technical details', [h('p', { class: 'mono' }, `${n.external_effect} · ${n.intent_key}`)])); // copy-lint: technical
  if (ui.done.has(key)) { card.appendChild(doneNote(ui.done.get(key))); return card; }
  const ref = h('input', { type: 'text', placeholder: 'External reference, e.g. the pull request URL', 'aria-label': 'External reference' });
  const confirm = h('button', { type: 'button', class: 'btn btn-primary btn-sm' }, 'It happened — continue');
  confirm.addEventListener('click', () => {
    if (!ref.value.trim()) { toast('Add the external reference you verified first.', 'error'); ref.focus(); return; }
    void act(confirm, () => api('POST', `/api/workflow-runs/${enc(n.run_id)}/intent-verification`,
      { intent_key: n.intent_key, outcome: 'confirmed', external_ref: ref.value.trim() }),
      'External effect verified. The run continues without repeating it.');
    pollSoon();
  });
  const notHappened = confirmBtn({ key: `intent-void:${key}`, cls: 'btn btn-sm', label: 'It did not happen',
    armedLabel: 'Confirm it did not happen',
    run: (b) => { void act(b, () => api('POST', `/api/workflow-runs/${enc(n.run_id)}/intent-verification`,
      { intent_key: n.intent_key, outcome: 'not_happened' }),
      'Recorded as not happened. Resume the run to try the step again.'); pollSoon(); } });
  card.appendChild(h('label', { class: 'field' }, h('span', null, 'Verified external reference'), ref));
  card.appendChild(decisionRow({ primary: confirm, secondary: notHappened }));
  return card;
}

// The accepted result is safe here; only the GitHub update failed. Retry asks the server to try the update again and never reruns the work.
function trackerFailedCard(n, key) {
  const card = h('article', { class: 'need card need-tracker-failed', 'aria-label': `GitHub update failed for ${n.code}` },
    needHead('alert', 'GitHub update', n),
    h('h3', { class: 'need-title' }, h('button', { type: 'button', class: 'linkish', onclick: () => openTask(n.task_id) }, n.code), ' ', n.title),
    h('p', { 'data-tracker': 'label' }, n.label || WRITEBACK_WORDS.failed),
    n.conflict ? conflictDetails(n) : h('p', { class: 'pre', 'data-tracker': 'detail' }, n.detail || 'GitHub did not accept the update.'),
    h('p', { class: 'hint' }, 'Retrying only saves the accepted result to GitHub again. The work is not run again.'));
  // No durable "done" here: a retry can come straight back failed, and then the card must stay actionable.
  // The button is busy while the request runs; the card is then redrawn from the server's state.
  const retry = h('button', { type: 'button', class: 'btn btn-primary btn-sm', 'data-tracker': 'retry' }, icon('resume'), 'Retry GitHub update');
  retry.addEventListener('click', () => act(retry, () => retryWriteback(n.task_id), retryNote));
  card.appendChild(decisionRow({ primary: retry }));
  return card;
}

function routinePausedCard(n, key) {
  const routine = (desk().routines || []).find((r) => r.id === n.routine_id);
  const card = h('article', { class: 'need card need-routine-paused', 'aria-label': 'Routine paused' },
    needHead('pause', 'Routine paused', n),
    h('h3', { class: 'need-title' }, routine?.name || 'Paused routine'),
    technicalDetails('Technical details',[h('p', null, `Routine ${n.routine_id} · revision ${n.revision} · ${n.failures} failures`)]),
    h('p', null, n.reason),
    h('p', { class: 'hint' }, 'Review the failure before resuming. Pause affects future occurrences, not current work.'));
  if (ui.done.has(key)) { card.appendChild(doneNote(ui.done.get(key))); return card; }
  const resume = h('button', { type: 'button', class: 'btn btn-primary btn-sm' }, icon('resume'), 'Resume');
  resume.addEventListener('click', () => automationAction(resume, `routine:${n.routine_id}`, () => api('POST', `/api/routines/${enc(n.routine_id)}/action`, { revision: n.revision, action: 'resume' })));
  card.appendChild(decisionRow({ primary: resume, more: [routine ? routineControls({ ...routine, revision: n.revision }, false) : null] }));
  return card;
}

export function sessLink(id, name) {
  return h('a', { class: 'sess-link', href: `#/session/${enc(id)}` }, isAssistantSession(id) ? assistantName() : name || sessionName(id) || 'Conversation');
}

export const sepEl = () => h('span', { class: 'sep', 'aria-hidden': 'true' }, '·');

export function needHead(iconName, label, n, extra) {
  const s = sessionById(n.session_id);
  const folder = n.kind === 'approval' ? needFolder(n) : sessionProject(s);
  const ws = wsName(folder);
  const t = n.task_id != null ? taskById(n.task_id) : null;
  const agentName = agentLabel(t) || agentLabel(s);
  const agent = n.kind !== 'approval' && agentName && !isAssistantSession(n.session_id) ? agentChip(t?.agent_id ?? s?.agent_id, agentName) : null;
  return h('div', { class: 'need-head' },
    h('span', { class: 'need-kind' }, icon(iconName, 'ico-sm'), label),
    n.session_id ? [sepEl(), sessLink(n.session_id, n.session_name)] : null,
    agent ? [sepEl(), agent] : null,
    ws ? [sepEl(), h('span', { title: wsPath(folder) }, ws)] : null,
    s?.draining || s?.quarantine_reason ? h('span', { class: 'routine-reason' }, activityText(s)) : null,
    extra || null);
}

export function doneNote(text) {
  return h('p', { class: 'sent-note', role: 'status' }, icon('check'), text);
}

// One decision layout for every card (spec §7.7): primary on the left, an optional second beside it,
// the destructive action far right. Anything else folds under More, which is not a decision.
export function decisionRow({ primary, secondary, destructive, more } = {}) {
  const mark = (b, role) => { if (b) b.dataset.decision = role; return b; };
  const extras = (more || []).filter(Boolean);
  return h('div', { class: 'need-actions decision-row' },
    mark(primary, 'primary'), mark(secondary, 'secondary'),
    extras.length ? h('details', { class: 'need-more' }, h('summary', { class: 'btn btn-sm' }, 'More'), h('div', { class: 'more-list' }, extras)) : null,
    h('span', { class: 'spacer' }), mark(destructive, 'destructive'));
}

// Opens one inline form under a card; the choice survives repaints because it lives in ui.formOpen.
function formToggle(key, name, label, cls = 'btn btn-sm', disabled = false) {
  const open = ui.formOpen.get(key) === name;
  const b = h('button', { type: 'button', class: cls, 'aria-expanded': String(open), disabled }, label);
  b.addEventListener('click', () => {
    if (open) ui.formOpen.delete(key); else ui.formOpen.set(key, name);
    render();
    if (!open) focusVisible(`[data-key="${CSS.escape(key)}"] .inline-form :is(textarea, select, input)`);
  });
  return b;
}

// A note form for Send back and Deny. `run` posts and returns the response, or nothing on failure.
function noteForm({ key, name, label, placeholder, submit, danger, required, run, sessionId, card }) {
  const dk = `${key}:${name}`;
  const ta = h('textarea', { rows: 2, placeholder, 'aria-label': label, value: sessionId ? '' : getDraft(dk) || '' });
  const send = h('button', { type: 'submit', class: `btn btn-sm ${danger ? 'btn-danger' : 'btn-primary'}` }, submit);
  const cancel = h('button', { type: 'button', class: 'btn btn-ghost btn-sm', onclick: () => { ui.formOpen.delete(key); render(); } }, 'Cancel');
  const form = h('form', { class: 'inline-form', novalidate: true }, ta, h('div', { class: 'form-actions' }, cancel, send));
  if (sessionId) {
    ta.dataset.inboxSession = sessionId;
    enhanceMessageInput(ta, inboxDraftKey(sessionId, { key, name }));
  } else ta.addEventListener('input', () => setDraft(dk, ta.value));
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const text = sessionId ? composeText(ta) : ta.value.trim();
    if (required && !text) { ta.focus(); return; }
    if (sessionId) sendWithUndo(sessionId, text, { input: ta, inbox: { key, name, card } });
    else if (await run(text, send)) {
      setDraft(dk, null);
      ui.formOpen.delete(key);
      document.activeElement?.blur();
      render();
    }
  });
  ta.addEventListener('keydown', (e) => { if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); form.requestSubmit(); } });
  return form;
}

// Off by default for every round and every action: the draft is keyed per scope so an earlier round never carries over.
export const pubKey = (setId, scope) => `pub:${setId}:${scope}`;
export function publishToggle(setId, who = '', scope = '1') {
  const key = pubKey(setId, scope);
  const input = h('input', { type: 'checkbox', checked: !!getDraft(key) });
  const label = h('label', {
    class: input.checked ? 'publish on' : 'publish',
    title: 'Off unless you tick it, and only for this one step.',
  }, input, who
    ? `Run ${who}'s next step with Autopilot permissions: it may push, open pull requests and contact people`
    : 'Run this step with Autopilot permissions: push, open pull requests and contact people');
  input.addEventListener('change', () => { setDraft(key, input.checked); label.classList.toggle('on', input.checked); });
  return { label, input };
}

export function openSessionBtn(id) {
  return id ? h('a', { class: 'btn btn-ghost btn-sm', href: `#/session/${enc(id)}` }, 'Open conversation') : null;
}

export function terminalBtn(id, cls = 'btn btn-sm', label = 'Open terminal') {
  const b = h('button', { type: 'button', class: cls, title: 'Open an interactive terminal on this session' }, icon('terminal'), label);
  b.addEventListener('click', (e) => {
    e.stopPropagation();
    act(b, () => api('POST', `/api/sessions/${enc(id)}/open`), 'Opening a terminal');
  });
  return b;
}

export function stopBtn(id, cls = 'btn btn-sm', danger = true, label = 'Stop') {
  return confirmBtn({
    key: `stop:${id}`, cls: danger ? `${cls} btn-danger` : cls, label, armedLabel: 'Confirm stop', iconName: 'stop',
    title: 'Stop this agent',
    run: (b) => act(b, () => api('POST', `/api/sessions/${enc(id)}/stop`), 'Stopping the agent'),
  });
}

export function clearAttentionBtn(id, label = 'Clear') {
  const b = h('button', { type: 'button', class: 'btn btn-ghost btn-sm', title: 'Dismiss the attention message' }, label);
  b.addEventListener('click', () => act(b, () => api('POST', `/api/sessions/${enc(id)}/clear-attention`), 'Attention cleared'));
  return b;
}

// Question rounds. Picks: { kind: choice|own|agent|owner|skipped, choice_id? }; own words are kept separately.
export const pickKey = (setId, round, qid) => `q:${setId}:${round}:${qid}`;
export const wordsKey = (setId, round, qid) => `w:${setId}:${round}:${qid}`;

export function normQuestion(q) {
  const base = q && q.body && typeof q.body === 'object' ? { ...q.body, ...q } : { ...q };
  base.choices = (Array.isArray(base.choices) ? base.choices : []).map((c) => ({
    id: String(c.id), label: c.label ?? String(c.id), detail: c.detail || '', recommended: !!c.recommended,
  }));
  return base;
}

export function currentPick(setId, round, q) {
  const words = getDraft(wordsKey(setId, round, q.id));
  const d = getDraft(pickKey(setId, round, q.id));
  const a = q.answer && typeof q.answer === 'object' ? q.answer : null;
  if (d) return { ...d, words: words ?? '' };
  if (a && a.kind) return { kind: a.kind, choice_id: a.choice_id ?? a.choiceId, words: words ?? a.words ?? '' };
  // A recommendation is a suggestion, not a decision: nothing is selected until the operator picks.
  return { kind: null, words: words ?? '' };
}

// Real decisions only: a Skip is submitted but decides nothing (the agent asks again next round).
export const pickDecided = (p) => pickReady(p) && p.kind !== 'skipped';

// Offer the publish toggle only when the request itself is about publishing.
const PUBLISH_RE = /\b(publish\w*|push\w*|pull[- ]request|open (?:a )?pr)\b/i;
export function publishRelevant(...parts) {
  return parts.flat(Infinity).some((t) => typeof t === 'string' && PUBLISH_RE.test(t));
}
export const questionsMentionPublish = (questions) => publishRelevant((questions || []).map((q) => [q.headline, q.why, q.assumption, q.blocks, ...(q.choices || []).map((c) => [c.label, c.detail])]));

export function pickReady(p) {
  if (!p || !p.kind) return false;
  if (p.kind === 'choice') return !!p.choice_id;
  if (p.kind === 'own') return !!String(p.words || '').trim();
  return true;
}

export function toAnswer(q, p) {
  const a = { question_id: q.id, kind: p.kind };
  if (p.kind === 'choice') a.choice_id = p.choice_id;
  if (p.kind === 'own') a.words = String(p.words).trim();
  return a;
}

export function questionField(setId, round, q, num) {
  const name = `q-${setId}-${round}-${q.id}`;
  const pick = currentPick(setId, round, q);
  const fs = h('fieldset', { class: pick.kind === 'own' ? 'q is-own' : 'q', 'data-qid': q.id });
  fs.appendChild(h('legend', null, h('div', { class: 'q-top' },
    h('span', { class: 'q-num', 'aria-hidden': 'true' }, num),
    h('span', { class: 'q-headline' }, q.headline || q.id),
    q.blocks || q.owner ? h('span', { class: 'q-tags' },
      q.blocks ? h('span', { class: 'chip chip-outline', title: 'What this blocks' }, `Blocks: ${q.blocks}`) : null,
      q.owner ? h('span', { class: 'chip chip-outline', title: 'Who else may answer this' }, icon('user', 'ico-xs'), q.owner) : null) : null)));
  const meta = [];
  if (q.why) meta.push(h('div', null, h('b', null, 'Why: '), q.why));
  if (q.assumption) meta.push(h('div', null, h('b', null, 'Assumed until answered: '), q.assumption));
  if (meta.length) fs.appendChild(h('div', { class: 'q-meta' }, meta));
  const radio = (value, checked) => h('input', { type: 'radio', name, value, checked });
  if (q.choices.length) {
    fs.appendChild(h('div', { class: 'choices' }, q.choices.map((c) => h('label', { class: 'choice' },
      radio(`c:${c.id}`, pick.kind === 'choice' && pick.choice_id === c.id),
      h('span', { class: 'choice-main' }, h('span', { class: 'choice-label' }, c.label), c.recommended ? h('span', { class: 'rec', title: 'Suggested by the agent; not chosen until you select it' }, 'Recommended') : null),
      c.detail ? h('span', { class: 'choice-detail' }, c.detail) : null))));
  }
  const alt = (value, label, title) => h('label', { class: 'alt', title }, radio(value, pick.kind === value), label);
  // The non-choice answers sit behind "Something else…"; a pick made there keeps the disclosure open.
  const other = h('details', { class: 'alts-more', open: pick.kind && pick.kind !== 'choice' ? true : null },
    h('summary', null, 'Something else…'),
    h('div', { class: 'alts' },
      alt('own', 'Answer in my own words', 'Answer in your own words'),
      alt('agent', 'Let the agent decide', 'The agent decides and says why'),
      q.owner ? alt('owner', `Leave for ${q.owner}`, 'The assumption stands until they answer') : null,
      alt('skipped', 'Skip for now', 'Not a decision: the agent proceeds on its assumption and the question is asked again next round')));
  fs.appendChild(other);
  const words = h('textarea', { rows: 2, placeholder: 'Your answer', 'aria-label': `Your answer to: ${q.headline || q.id}`, value: pick.words || '' });
  fs.appendChild(h('div', { class: 'own' }, words));
  fs.addEventListener('change', (e) => {
    const t = e.target;
    if (t.type !== 'radio') return;
    const v = t.value;
    setDraft(pickKey(setId, round, q.id), v.startsWith('c:') ? { kind: 'choice', choice_id: v.slice(2) } : { kind: v });
    fs.classList.toggle('is-own', v === 'own');
    fs.classList.remove('invalid');
    if (v === 'own') words.focus();
  });
  words.addEventListener('input', () => {
    setDraft(wordsKey(setId, round, q.id), words.value);
    fs.classList.remove('invalid');
  });
  return fs;
}

export function questionCard(n, key) {
  const setId = n.set_id;
  const round = n.round ?? 1;
  const card = h('article', { class: 'card need need-questions', 'aria-label': `Questions: ${n.title || ''}` });
  card.appendChild(needHead('question', 'Questions', n, round > 1 ? h('span', { class: 'chip chip-outline' }, `Round ${round}`) : null));
  if (n.title) card.appendChild(h('h3', { class: 'need-title' }, n.title));
  if (ui.done.get(key)) {
    card.classList.add('sent');
    card.appendChild(doneNote(deliveryText({ delivery: ui.done.get(key) }, 'Answers sent. The agent continues with them.')));
    return card;
  }
  if (n.intro) card.appendChild(h('div', { class: 'need-intro' }, md(n.intro)));
  const questions = (n.questions || []).map(normQuestion).filter((q) => !q.withdrawn);
  const form = h('form', { class: 'qform', novalidate: true });
  let group = null;
  questions.forEach((q, i) => {
    if (q.group && q.group !== group) { form.appendChild(h('div', { class: 'q-group' }, q.group)); group = q.group; }
    form.appendChild(questionField(setId, round, q, i + 1));
  });
  const agent = isAssistantSession(n.session_id) ? assistantName() : agentLabel(sessionById(n.session_id)) || 'the agent';
  const pub = publishToggle(setId, agent, String(round));
  const showPub = questionsMentionPublish(questions);
  const progress = h('span', { class: 'q-progress', 'aria-live': 'polite' });
  const send = h('button', { type: 'submit', class: 'btn btn-primary', 'data-decision': 'primary' }, icon('check'), 'Send answers');
  form.appendChild(h('div', { class: 'q-foot need-actions decision-row' }, showPub ? pub.label : null, h('span', { class: 'spacer' }), progress, send));
  const update = () => {
    const picks = questions.map((q) => currentPick(setId, round, q));
    const ready = picks.filter(pickReady).length;
    const decided = picks.filter(pickDecided).length;
    const skipped = ready - decided;
    progress.textContent = `${decided} of ${questions.length} decided${skipped ? `, ${skipped} skipped` : ''}`;
    send.disabled = ready < questions.length || send.classList.contains('busy');
  };
  form.addEventListener('change', update);
  form.addEventListener('input', update);
  update();
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const answers = [];
    let firstBad = null;
    for (const q of questions) {
      const pick = currentPick(setId, round, q);
      const field = Array.from(form.querySelectorAll('fieldset.q')).find((f) => f.dataset.qid === q.id);
      if (!pickReady(pick)) {
        field?.classList.add('invalid');
        firstBad ||= field;
        continue;
      }
      field?.classList.remove('invalid');
      answers.push(toAnswer(q, pick));
    }
    if (firstBad) {
      firstBad.scrollIntoView({ block: 'center', behavior: 'smooth' });
      toast('Choose an answer for each question, or Skip it.', 'error');
      return;
    }
    const res = await act(send, () => api('POST', `/api/questions/${enc(setId)}/answers`, { answers, allow_publish: showPub && pub.input.checked }), (r) => deliveryText(r, 'Answers sent'));
    if (res) {
      clearDrafts(`q:${setId}:`);
      clearDrafts(`w:${setId}:`);
      clearDrafts(`pub:${setId}:`);
      ui.done.set(key, res.delivery || 'sent');
      send.blur();
      render();
    }
  });
  card.appendChild(form);
  return card;
}

export function settledCard(n, key) {
  const card = h('article', { class: 'card need need-settled', 'aria-label': `Ready to implement: ${n.title || ''}` });
  card.appendChild(needHead('sparkle', 'Ready to implement', n));
  if (n.title) card.appendChild(h('h3', { class: 'need-title' }, n.title));
  if (ui.done.get(key)) {
    card.classList.add('sent');
    card.appendChild(doneNote('Implementation started.'));
    return card;
  }
  if (n.summary) card.appendChild(h('div', { class: 'need-text' }, md(n.summary)));
  if (n.brief) {
    card.appendChild(details(`brief:${n.set_id}`, !isLong(n.brief, 10, 900), 'brief',
      [icon('chevR', 'ico-sm'), 'Implementation brief'],
      expandable(md(n.brief), `brief:${n.set_id}`, isLong(n.brief, 14, 1400))));
  }
  const pub = publishToggle(n.set_id, isAssistantSession(n.session_id) ? assistantName() : agentLabel(sessionById(n.session_id)) || 'the agent', 'start');
  const showPub = publishRelevant(n.summary, n.brief);
  const start = h('button', { type: 'button', class: 'btn btn-primary' }, icon('play'), 'Start implementation');
  start.addEventListener('click', async () => {
    const res = await act(start, () => api('POST', `/api/questions/${enc(n.set_id)}/start`, { allow_publish: showPub && pub.input.checked }), 'Implementation started');
    if (res) {
      setDraft(pubKey(n.set_id, 'start'), null);
      ui.done.set(key, true);
      render();
    }
  });
  const sendBack = formToggle(key, 'send-back', 'Send back…', 'btn', !n.session_id);
  const cancel = n.task_id != null ? cancelMissionBtn(n.task_id, key, 'More') : null;
  if (showPub) card.appendChild(h('div', { class: 'need-actions' }, pub.label));
  card.appendChild(decisionRow({ primary: start, secondary: sendBack, more: [cancel] }));
  if (n.session_id && ui.formOpen.get(key) === 'send-back') {
    card.appendChild(noteForm({ key, name: 'send-back', label: 'What should change?', placeholder: 'Tell the agent what to change before it starts.', submit: 'Send back', required: true,
      sessionId: n.session_id }));
  }
  return card;
}

// Cancelling a mission is two-step like every destructive action; the armed state survives repaints.
export function cancelMissionBtn(taskId, key, where, cls = 'btn btn-sm btn-danger') {
  return confirmBtn({ key: `cancel:${where}:${key}`, cls, label: 'Cancel mission…', armedLabel: 'Confirm cancel',
    run: (b) => act(b, () => cancelMissionRequest(taskId), 'Mission cancelled') });
}

export function attentionCard(n, inSession, key = needKey(n)) {
  const card = h('article', { class: 'card need need-attention', 'aria-label': 'Attention' });
  card.appendChild(needHead('bell', 'Attention', n));
  card.appendChild(h('div', { class: 'need-text' }, md(n.message || 'The agent needs you.')));
  if (ui.done.get(`replied:${key}`)) card.appendChild(doneNote(ui.done.get(`replied:${key}`)));
  const url = safeUrl(n.url);
  const reply = formToggle(key, 'reply', 'Reply…', 'btn btn-primary btn-sm', !n.session_id);
  const link = url ? h('a', { class: 'btn btn-sm', href: url, target: '_blank', rel: 'noopener noreferrer', title: url }, icon('external'), `Open link: ${new URL(url, location.href).host}`) : null;
  card.appendChild(decisionRow({
    primary: reply, secondary: link,
    destructive: n.session_id && !inSession ? clearAttentionBtn(n.session_id, 'Dismiss') : null,
    more: [inSession ? null : openSessionBtn(n.session_id)],
  }));
  if (n.session_id && ui.formOpen.get(key) === 'reply') {
    card.appendChild(noteForm({ key, name: 'reply', label: 'Your reply', placeholder: 'Reply to the agent', submit: 'Send reply', required: true,
      sessionId: n.session_id, card: n }));
  }
  return card;
}

export function messageBudgetCard(n, key, inSession) {
  const taskId = messageBudgetMission(n.scope);
  const scope = taskId ? taskRef(taskId) : n.scope ? h('span', null, 'Conversation') : null;
  const card = h('article', { class: 'card need need-message-budget', 'aria-label': 'Message wake limit' },
    needHead('pause', 'Message wake limit', n, scope ? [sepEl(), scope] : null));
  const done = ui.done.get(key);
  if (done) {
    card.appendChild(doneNote(done === 'allow' ? 'Ten more message wakes allowed.' : 'Kept paused. The messages stay in the thread.'));
    return card;
  }
  const messages = n.messages || [];
  const messageCount = n.message_count ?? messages.length;
  card.appendChild(h('div', { class: 'need-text' },
    h('p', null, `${taskId ? 'This mission' : 'This conversation'} has used ${n.used} of ${n.limit} automatic message wakes. ${plural(messageCount, 'direct message')} waiting.`),
    h('p', { class: 'hint' }, 'Allowing more lets the conversation continue; it does not change the agent’s permissions.'),
    h('p', { class: 'hint' }, messageCount > messages.length ? `Showing ${messages.length} of ${messageCount} messages. ` : '', `Keep paused marks all ${messageCount} as read. They remain in the thread.`)));
  if (messages.length) {
    card.appendChild(details(`budget-mail:${key}`, false, 'brief',
      [icon('chevR', 'ico-sm'), `Waiting messages (${messageCount})`],
      h('div', { class: 'feed message-thread budget-messages' }, sortedMail(messages, true).map((m) => mailItem(m)))));
  }
  let sending = false;
  const choose = async (action, btn) => {
    if (sending) return;
    const body = { action, scope: btn.dataset.scope, decision_id: btn.dataset.decisionId };
    sending = true;
    const other = action === 'allow' ? quiet : allow;
    other.disabled = true;
    const res = await act(btn, () => api('POST', `/api/sessions/${enc(n.session_id)}/message-wakes`, body),
      action === 'allow' ? 'Ten more message wakes allowed' : 'Kept paused. Messages retained in the thread');
    sending = false;
    other.disabled = false;
    if (res) {
      ui.done.set(key, action);
      if (sv.id === n.session_id) loadDetail(false);
      render();
    }
  };
  const decision = { scope: n.scope || '', decisionId: n.decision_id || '' };
  const allow = h('button', { type: 'button', class: 'btn btn-primary btn-sm', dataset: decision, onclick: () => choose('allow', allow) }, 'Allow 10 more');
  const quiet = h('button', { type: 'button', class: 'btn btn-sm', dataset: decision, title: `Keep this paused and mark all ${messageCount} waiting messages as read; the thread keeps them`, onclick: () => choose('dismiss', quiet) }, 'Keep paused');
  card.appendChild(decisionRow({ primary: allow, secondary: quiet, more: [inSession ? null : openSessionBtn(n.session_id)] }));
  return card;
}

export const STALL_LABEL = { ended: 'Ended early', failed: 'Couldn’t finish', interrupted: 'Interrupted', blocked: 'Blocked', assistant_disabled: 'Assistant turned off' };
export const STALL_TEXT = {
  ended: 'The agent ended its turn, but its mission is still open.',
  failed: 'The agent’s last turn ended with an error.',
  get interrupted() { return `${personal().product} stopped while this agent was working. The turn was not restarted automatically.`; },
  get assistant_disabled() { return `${assistantName()} is turned off.`; },
  blocked: 'The agent reported its mission is blocked.',
};

// The mission this session is working on now: its current assignment, else an open mission it owns.
function currentMission(sessionId) {
  const assigned = taskById(sessionById(sessionId)?.task_id);
  if (assigned) return assigned.owner_session === sessionId && ['active','blocked'].includes(assigned.status) && !assigned.reviewed ? assigned : null;
  return (desk().tasks || []).filter((t) => t.owner_session === sessionId && ['active', 'blocked'].includes(t.status) && !t.reviewed)
    .sort((a, b) => (toMs(b.updated_at) || 0) - (toMs(a.updated_at) || 0) || b.id - a.id)[0];
}

const EXIT_CODE_RE = /exit(?:ed)?\s*(?:with\s*)?code|\bcode\s+-?\d+/i;

export function stalledCard(n, inSession, key = `stalled:${n.session_id}`) {
  const id = n.session_id;
  const card = h('article', { class: `card need need-stalled reason-${n.reason || 'ended'}`, 'aria-label': 'Stalled session' });
  const failed = n.reason === 'failed';
  // "Couldn't finish: <plain reason>". A bare exit code is not a reason: the real error stays under Details.
  const plain = n.detail && !EXIT_CODE_RE.test(n.detail) ? firstLine(String(n.detail)) : '';
  const label = failed ? `${STALL_LABEL.failed}: ${plain ? truncate(plain, 140) : COPY.stoppedEarly}` : STALL_LABEL[n.reason] || 'Stalled';
  card.appendChild(needHead(failed ? 'alert' : 'pause', label, n));
  if (!failed) card.appendChild(h('div', { class: 'need-text' }, n.detail ? md(n.detail) : STALL_TEXT[n.reason] || 'The session stopped making progress.'));
  else if (n.detail) card.appendChild(details(`stalled-detail:${id}`, false, 'disclosure', [COPY.details], h('div', { class: 'need-text muted' }, md(n.detail))));
  if (n.last_message) {
    card.appendChild(h('p', { class: 'need-quote muted', 'data-stalled': 'last-message', title: firstLine(n.last_message) }, truncate(firstLine(n.last_message), 160)));
  }
  const task = currentMission(id);
  const blocked = task?.status === 'blocked';
  const resume = h('button', { type: 'button', class: 'btn btn-primary btn-sm' }, icon('resume'), failed ? 'Retry' : 'Resume');
  resume.addEventListener('click', () => act(resume, () => api('POST', `/api/sessions/${enc(id)}/resume`, {}), 'Resuming the agent'));
  card.appendChild(decisionRow({
    primary: blocked ? formToggle(key, 'fix', 'Fix and resume…', 'btn btn-primary btn-sm') : resume,
    secondary: formToggle(key, 'send-back', 'Send back…'),
    // Stop is destructive, so it sits in the overflow menu rather than beside Retry.
    more: [blocked ? resume : null, task && !fixedReviewTeam(task) ? formToggle(key, 'reassign', 'Give it to another agent…') : null,
      inSession ? null : stopBtn(id), inSession ? null : terminalBtn(id, 'btn btn-sm', 'Open in terminal')],
  }));
  if (blocked && ui.formOpen.get(key) === 'fix') card.appendChild(blockedRecoveryForm(task));
  if (ui.formOpen.get(key) === 'send-back') {
    card.appendChild(noteForm({ key, name: 'send-back', label: 'What should change?', placeholder: 'Tell the agent what to do differently. It resumes with this note.', submit: 'Send back', required: true,
      run: (text, btn) => act(btn, () => api('POST', `/api/sessions/${enc(id)}/resume`, { text }), 'Sent back. Resuming the agent') }));
  }
  const panel = task && reassignPanel(key, task, () => {});
  if (panel) card.appendChild(panel);
  return card;
}

export function reassignPanel(key, task, done) {
  if (ui.formOpen.get(key) !== 'reassign' || fixedReviewTeam(task)) return null;
  return reassignForm(task, {
    onCancel: () => { ui.formOpen.delete(key); render(); },
    onDone: (name) => { ui.formOpen.delete(key); done(name); document.activeElement?.blur(); pollSoon(); render(); },
  });
}

export function doneWhenEl(text, cls = 'done-when') {
  return text ? h('div', { class: cls }, h('span', { class: 'lbl' }, 'Goal'), h('span', { class: 'dw-text' }, text)) : null;
}

const followOutcome = r => r?.follow_up?.kind === 'owner' ? 'follow' : r?.follow_up?.kind === 'separate' ? 'follow-separate' : 'follow-sent';
const REVIEW_FOLLOW_NOTES = {
  follow: { toast: 'Sent back to the agent', note: 'Sent back to the agent. It picks up from your note.' },
  'follow-separate': {
    toast: 'A separate follow-up mission was started from your note.',
    note: 'A separate follow-up mission was started from your note.' },
  'follow-sent': { toast: 'Your note was sent', note: 'Your note was sent. Check the mission to see who picked it up.' },
};

// A review preview is four lines. "Show more" appears only when the text is actually clipped.
function previewClamp(content, key) {
  const isOpen = expanded.has(key);
  const wrap = h('div', { class: isOpen ? 'clamp clamp-4 open' : 'clamp clamp-4' }, content);
  const btn = h('button', { type: 'button', class: 'linkish more', 'aria-expanded': String(isOpen), hidden: !isOpen }, isOpen ? 'Show less' : 'Show more');
  btn.addEventListener('click', (e) => {
    e.stopPropagation();
    const open = !wrap.classList.contains('open');
    wrap.classList.toggle('open', open);
    btn.textContent = open ? 'Show less' : 'Show more';
    btn.setAttribute('aria-expanded', String(open));
    if (open) expanded.add(key); else expanded.delete(key);
    fit();
  });
  // Measured on every toggle: an open preview is never clipped, and a closed one is clipped only if it overflows.
  // Only a clipped preview gets the fade and the Show more link.
  function fit() {
    const clipped = !wrap.classList.contains('open') && wrap.scrollHeight > wrap.clientHeight + 1;
    wrap.classList.toggle('clipped', clipped);
    btn.hidden = !(clipped || wrap.classList.contains('open'));
  }
  requestAnimationFrame(fit);
  return h('div', null, wrap, btn);
}

export function reviewCard(n, key, inSession) {
  const taskId = n.task_id;
  const task = taskById(taskId);
  const code = n.code || task?.code || `T-${taskId}`;
  const card = h('article', { class: 'card need need-review', 'aria-label': `Review ${code}` });
  card.appendChild(  needHead('inbox', 'Result', n));
  if ((n.outcome || task?.outcome) === 'partial' || n.partial_tasks?.length) {
    card.appendChild(h('span', { class: 'badge' }, 'Partial'));
  }
  card.appendChild(h('h3', { class: 'need-title' },
    h('button', { type: 'button', class: 'linkish chip chip-code', onclick: () => openTask(taskId), title: 'Mission details' }, code), ' ', n.title || ''));
  const done = ui.done.get(key);
  if (done) {
    card.classList.add('sent');
    card.appendChild(doneNote(REVIEW_FOLLOW_NOTES[done]?.note
      || (String(done).startsWith('reassign:') ? `Reassigned to ${done.slice(9)}. A fresh conversation picks it up.` : 'Accepted.')));
    return card;
  }
  const dw = doneWhenEl(task?.done_when);
  if (dw) card.appendChild(dw);
  // A reviewed result that is not accepted now: the earlier review stays on record, and only a fresh review can settle it.
  if (n.reviewed) {
    card.appendChild(h('p', { class: 'hint-warn' }, n.review_state === 'not_achieved'
      ? 'The last review found it not achieved. Review it again to decide what happens next.'
      : 'This result was reviewed but no verdict was recorded. Review it again to decide.'));
  }
  card.appendChild(h('div', { class: 'need-text' }, n.result
    ? previewClamp(md(n.result), `result:${taskId}`)
    : h('p', { class: 'muted' }, 'Finished without a written result.')));
  if (n.partial_reports?.length) {
    card.appendChild(h('p', { class: 'hint-warn' }, `Accept includes these current partial reports: ${n.partial_tasks.join(', ')}.`));
    for (const report of n.partial_reports) {
      card.appendChild(h('h4', {}, `${report.code} ${report.title}`));
      card.appendChild(h('div', { class: 'need-text' }, md(report.result || 'No written result.')));
    }
  }
  const contract = task?.criteria?.length && !task.workflow_step_run_id;
  const accept = contract
    ? h('button', { type: 'button', class: 'btn btn-primary btn-sm' }, 'Review criteria')
    : h('button', { type: 'button', class: 'btn btn-primary btn-sm', title: 'Accept this mission and its finished sub-missions together' }, icon('check'), 'Accept');
  const blockers = acceptBlockers(n, key);
  if (blockers.length) {
    accept.disabled = true;
    accept.setAttribute('aria-describedby', `lock-${fingerprint(key)}`);
    card.appendChild(h('p', { class: 'accept-lock', id: `lock-${fingerprint(key)}`, role: 'note' }, icon('shield', 'ico-sm'),
      h('span', null, 'Accept is locked: ', blockers.map((b) => b.reason).filter(Boolean).join(' ')
        || 'other work in this mission is still open. Answer or finish it first.')));
  }
  accept.addEventListener('click', async () => {
    if (contract) { openTask(taskId); return; }
    const body = { action: 'accept' };
    if (n.review_identity) body.review_identity = n.review_identity;
    const res = await act(accept, () => api('POST', `/api/tasks/${enc(taskId)}/action`, body), `${code} accepted`);
    if (res) { ui.done.set(key, 'accept'); render(); }
  });
  card.appendChild(n.reviewed
    ? decisionRow({ primary: accept, more: [inSession ? null : openSessionBtn(n.session_id)] })
    : decisionRow({
      primary: accept,
      secondary: formToggle(key, 'send-back', 'Send back…'),
      more: [!fixedReviewTeam(task) ? formToggle(key, 'reassign', 'Give it to another agent…') : null, cancelMissionBtn(taskId, key, 'review'), inSession ? null : openSessionBtn(n.session_id)],
    }));
  if (ui.formOpen.get(key) === 'send-back') {
    card.appendChild(noteForm({ key, name: 'send-back', label: 'What should change?', placeholder: 'What should happen next? The same agent picks it up.', submit: 'Send back', required: true,
      run: async (text, btn) => {
        let outcome = 'follow-sent';
        const res = await act(btn, () => api('POST', `/api/tasks/${enc(taskId)}/action`, { action: 'follow_up', text }), (r) => {
          outcome = followOutcome(r);
          return REVIEW_FOLLOW_NOTES[outcome].toast;
        });
        if (res) ui.done.set(key, outcome);
        return res;
      } }));
  }
  const panel = reassignPanel(key, task || { id: taskId, code }, (name) => ui.done.set(key, `reassign:${name}`));
  if (panel) card.appendChild(panel);
  return card;
}

// Reassign: another agent takes the mission over in a fresh conversation, starting from the work so far.
export function reassignForm(t, { onCancel, onDone }) {
  const code = t.code || `T-${t.id}`;
  const current = t.agent_id ?? null;
  const options = missionAgents().filter((a) => a.id !== current).sort((a, b) => (Number(isDefaultAgent(b)) - Number(isDefaultAgent(a))) || byName(a, b));
  if (!options.length) {
    return h('div', { class: 'reassign-form empty-note' }, h('p', { class: 'hint' }, 'There’s no other agent to give it to. ', h('a', { href: '#/agents/new' }, 'Add an agent'), '.'),
      h('button', { type: 'button', class: 'btn btn-ghost btn-sm', onclick: onCancel }, 'Close'));
  }
  const dk = `reassign:${t.id}`;
  const sel = h('select', { 'aria-label': `Give ${code} to` }, options.map((a) => h('option', { value: a.id }, a.name)));
  const picked = getDraft(`${dk}:agent`);
  if (picked && options.some((a) => a.id === picked)) sel.value = picked;
  sel.addEventListener('change', () => setDraft(`${dk}:agent`, sel.value));
  const ta = h('textarea', { rows: 2, placeholder: 'Anything the new agent should know (optional)', 'aria-label': 'Note for the new agent', value: getDraft(`${dk}:text`) || '' });
  ta.addEventListener('input', () => setDraft(`${dk}:text`, ta.value));
  const hint = h('p', { class: 'hint' });
  const showHint = () => {
    const a = agentById(sel.value);
    hint.textContent = a ? `${a.name}${a.role ? `: ${firstLine(a.role).replace(/[.!\s]+$/, '')}` : ''}. It starts a fresh conversation with the work so far.` : '';
  };
  sel.addEventListener('change', showHint);
  showHint();
  const send = h('button', { type: 'submit', class: 'btn btn-primary btn-sm' }, icon('bot'), 'Reassign');
  const form = h('form', { class: 'reassign-form', novalidate: true },
    h('label', { class: 'field' }, h('span', null, 'Give it to'), sel),
    h('label', { class: 'field' }, h('span', null, 'Note', h('small', null, 'optional')), ta),
    recoveryFields(t),
    hint,
    h('div', { class: 'form-actions' }, h('button', { type: 'button', class: 'btn btn-ghost btn-sm', onclick: onCancel }, 'Cancel'), send));
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const agent = sel.value;
    const name = options.find((a) => a.id === agent)?.name || agent;
    const body = { action: 'reassign', agent };
    const workspace = formValue(form, 'workspace');
    const permissions = formValue(form, 'permissions');
    if (workspace && workspace !== wsPath(t.workspace)) body.workspace = workspace;
    if (permissions) body.permissions = permissions;
    const text = ta.value.trim();
    if (text) body.text = text;
    const res = await act(send, () => api('POST', `/api/tasks/${enc(t.id)}/action`, body), `${code} reassigned to ${name}`);
    if (res) {
      clearDrafts(`${dk}:`);
      onDone(name);
    }
  });
  ta.addEventListener('keydown', (e) => { if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); form.requestSubmit(); } });
  return form;
}

// ---------- M4 operator controls ----------

export const DIR_TRUST = '--add-dir grants read and write file access AND loads .github/skills and .github/agents as trusted configuration. Read-only still relies on --deny-tool write, not a read-only directory grant.'; // copy-lint: technical
export const DIR_TRUST_PLAIN = 'The agent can read and change files in these folders, and it trusts the skills and agents stored in them.';
export const directoryLines = (value) => [...new Set(String(value || '').split(/\r?\n/).map((s) => s.trim()).filter(Boolean))];
export const stepKeys = (value) => String(value || '').split(',').map((s) => s.trim()).filter(Boolean);

export function allowedDirsField(dirs = [], scope = '') {
  return h('div', null,
    h('label', { class: 'field' }, h('span', null, 'Allowed extra directories'),
      h('textarea', { name: 'allowed_dirs', rows: 3, value: dirs.join('\n'), spellcheck: 'false', placeholder: 'One existing directory per line' })),
    h('p', { class: 'hint hint-warn' }, DIR_TRUST_PLAIN),
    technicalDetails('Technical details', [h('p', { class: 'hint' }, DIR_TRUST)], `trust:${scope}`));
}

export function projectDirsEditor(project) {
  const field = allowedDirsField(project.allowed_dirs || [], `project:${project.id}`);
  const remotes = runtimeList().filter((r) => r.capabilities?.remote_capable);
  const existingRemotes = project.remote_dirs && typeof project.remote_dirs === 'object' ? project.remote_dirs : {};
  const remoteFields = remotes.length
    ? h('fieldset', { class: 'field' },
      h('legend', null, 'Remote server folders'),
      h('p', { class: 'hint' }, 'Working directory on each remote server when missions for this project run there.'),
      ...remotes.map((rt) => h('label', { class: 'field' },
        h('span', null, rt.name),
        h('input', { name: `remote_dir:${rt.id}`, value: existingRemotes[rt.id] || '', autocomplete: 'off', spellcheck: 'false', placeholder: rt.config?.default_workdir || '/workspace' }))))
    : null;
  const save = h('button', { type: 'submit', class: 'btn btn-sm' }, 'Save directories');
  const form = h('form', { class: 'form-grid' }, field, remoteFields, h('div', { class: 'form-actions' }, save));
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    const allowed_dirs = directoryLines(form.elements.namedItem('allowed_dirs').value);
    const body = { path: project.path, allowed_dirs };
    if (remotes.length) {
      const remote_dirs = { ...existingRemotes };
      for (const rt of remotes) {
        const val = String(form.elements.namedItem(`remote_dir:${rt.id}`)?.value || '').trim();
        if (val) remote_dirs[rt.id] = val; else delete remote_dirs[rt.id];
      }
      body.remote_dirs = remote_dirs;
    }
    const result = await act(save, () => api('POST', '/api/projects', body), 'Project directories saved');
    if (result) { document.activeElement?.blur(); loadProject(); }
  });
  return h('details', { class: 'add-form' }, h('summary', null, remotes.length ? 'Directory grants & remote folders' : 'Directory grants'), form);
}

export async function m4Decision(button, key, path, body) {
  if (ui.done.has(key) || automationBusy.has(key)) return;
  const result = await automationAction(button, key, () => api('POST', path, body));
  if (result) { ui.done.set(key, 'Decision recorded.'); render(); }
  return result;
}

export function approvalCard(n, key) {
  const id = n.approval_id || n.id;
  const dir = n.scope_kind === 'dir_access';
  const trustsFolders = dir || n.trust_disclosure;
  const card = h('article', { class: 'card need need-approval', 'aria-label': dir ? 'Folder access request' : 'Action approval request' },
    needHead('shield', 'Access', n),
    h('h3', null, agentChip(n.agent_id, n.agent_name || agentById(n.agent_id)?.name || n.agent_id),
      n.task_id != null ? [' ', h('button', { type: 'button', class: 'linkish chip', onclick: () => openTask(n.task_id) }, n.code || taskCode(n.task_id))] : null,
      dir ? ' requests access to this folder' : ' requests approval for this action'),
    h('p', { class: 'pre literal' }, n.target),
    h('p', { class: 'pre literal' }, n.reason),
    trustsFolders ? h('p', { class: 'trust-plain' }, 'Allowing this lets the agent read and change files there, and use any skills or agents stored in that folder.') : null,
    technicalDetails('Technical details', [h('p', { class: 'mono' }, `${id} · ${n.scope_kind}`), trustsFolders ? h('p', { class: 'hint hint-warn' }, DIR_TRUST) : null]),
    n.expires_at ? h('p', { class: 'hint' }, 'Request expires ', timeEl(n.expires_at)) : null);
  if (ui.done.has(key)) { card.appendChild(doneNote(ui.done.get(key))); return card; }
  if (approvalExpired(n)) {
    card.appendChild(h('p', { class: 'hint-warn', role: 'status' }, 'This request has expired. Wait for a new request.'));
    return card;
  }
  const decide = (button, body) => {
    // Reconciliation can leave an old card in view while the operator edits a note.
    // Only the actual current request may use this form's decision.
    const pending = desk().needs_you ?? (desk().grouped_needs || []).flatMap((g) => g.items || []);
    const current = pending.find((m) => m.kind === 'approval' && needKey(m) === key);
    if (!current || approvalExpired(current)) {
      toast('This request has expired or changed. Review the current request before deciding.', 'error');
      ui.formOpen.delete(key);
      document.activeElement?.blur();
      render();
      pollSoon();
      return;
    }
    return m4Decision(button, key, `/api/approvals/${enc(id)}/decision`, { decision_id: n.decision_id, ...body });
  };
  const expiry = h('select', { 'aria-label': 'Allow for' },
    h('option', { value: 'single_run' }, 'This turn'),
    h('option', { value: 'hour' }, '1 hour'),
    n.task_id != null ? h('option', { value: 'mission' }, 'This mission') : null,
    n.scope_kind === 'dir_access' && n.workspace_id != null ? h('option', { value: 'project' }, 'Always in this project') : null);
  const approve = h('button', { type: 'button', class: 'btn btn-primary btn-sm' }, 'Approve');
  approve.addEventListener('click', () => decide(approve, { action: 'approve', duration: expiry.value }));
  card.append(h('label', { class: 'field allow-for' }, h('span', null, 'Allow for'), expiry),
    decisionRow({ primary: approve, destructive: formToggle(key, 'deny', 'Deny…', 'btn btn-sm btn-danger') }));
  if (ui.formOpen.get(key) === 'deny') {
    card.appendChild(noteForm({ key, name: 'deny', label: 'Denial note', placeholder: 'Optional: tell the agent why', submit: 'Deny', danger: true,
      run: async (text, btn) => {
        return decide(btn, { action: 'deny', ...(text ? { note: text } : {}) });
      } }));
  }
  return card;
}

// A person-owned task waiting on a human: brief, done condition and the
// save form, right where the operator looks for things that need them.
export function humanTaskCard(n, key) {
  const t = taskById(n.task_id);
  const task = { ...(t || {}), id: n.task_id, code: n.code || t?.code, title: n.title,
    assigned_to: n.assigned_to ?? t?.assigned_to, due_at: n.due_at ?? t?.due_at,
    output_schema: n.output_schema ?? t?.output_schema };
  const card = h('article', { class: 'card need need-human-task', 'aria-label': `Your task ${task.code || ''}` },
    needHead('user', 'Your task', n),
    h('h3', null, h('button', { type: 'button', class: 'linkish', onclick: () => openTask(n.task_id) }, task.code || taskCode(n.task_id)), ' ', n.title),
    n.brief ? expandable(md(n.brief), `human-brief:${n.task_id}`, isLong(n.brief, 10, 900)) : null,
    n.done_when ? h('p', { class: 'hint' }, h('strong', null, 'Goal: '), inline(String(n.done_when))) : null);
  if (ui.done.has(key)) { card.appendChild(doneNote(ui.done.get(key))); return card; }
  card.appendChild(humanTaskForm(task, () => { ui.done.set(key, 'Saved. The task is complete.'); render(); }));
  return card;
}

export function workflowGateCard(n, key, graph = null) {
  const mission = !graph ? reviewedGateMission(n) : null;
  const reviewed = graph?.reviewed;
  const resultGate = reviewed || mission;
  const stepLabel = (step) => !resultGate ? step : step === 'lead' ? 'Lead' : step === 'review' ? 'Reviewer' : step;
  const workflow = !resultGate && (desk().workflows || []).find((w) => w.id === n.workflow_id);
  const name = resultGate ? null : h('span', null, workflow?.name || n.workflow_id);
  if (name && !workflow) loadGateWorkflowName(name, n.workflow_id);
  const title = graph?.title || mission?.title;
  const prompt = title && typeof n.prompt === 'string' && n.prompt.startsWith(`${title}\n`)
    ? n.prompt.slice(title.length + 1) : n.prompt;
  const card = h('article', { class: `card need need-workflow-gate${resultGate ? ' result-gate' : ''}`,
    'aria-label': resultGate ? 'Decide on this result' : `Workflow gate ${n.step_key}`, 'data-gate-key': key },
    reviewed ? null : needHead('inbox', mission ? 'Ready to review' : 'Gate', n),
    reviewed ? null : mission ? h('h3', null, title || 'Reviewed mission') : h('h3', null, name, ' / ', n.step_key, ` · Attempt ${n.attempt}`),
    graph ? null : h('a', { href: `#/workflow-run/${enc(n.run_id)}` }, mission ? 'Open reviewed mission' : 'Open workflow run'),
    h('p', { class: 'pre' }, prompt),
    reviewed ? h('div', { class: 'inline-form' }, (n.upstream || []).filter((s) => graph.hasStep(s.step_key)).map(s =>
      h('button', { type: 'button', class: 'linkish', onclick: () => graph.select(s.step_key) }, `Inspect ${s.step_key === 'review' ? 'review findings' : 'lead work'}`)))
    : h('ul', { class: 'mini-rows' }, (n.upstream || []).map((s) => h('li', null,
      graph?.hasStep(s.step_key)
        ? h('button', { type: 'button', class: 'linkish', 'aria-label': `Inspect step ${s.step_key}`, onclick: () => graph.select(s.step_key) }, s.step_key)
         : h('strong', null, stepLabel(s.step_key)),
      ' ', s.task_id != null ? h('button', { type: 'button', class: 'linkish', onclick: () => openTask(s.task_id) }, s.mission_code || taskCode(s.task_id)) : null,
      h('p', { class: 'pre' }, s.output_summary || '')))));
  if (ui.done.has(key)) { card.appendChild(doneNote(ui.done.get(key))); return card; }
  const note = h('textarea', { rows: 2, value: getDraft(`${key}:note`) ?? n.note ?? '', placeholder: 'Optional feedback for the next step' });
  note.addEventListener('input', () => setDraft(`${key}:note`, note.value));
  const targets = n.send_back_targets || [];
  // The chosen target is a draft of this exact decision, so a repaint keeps it and a replaced decision starts fresh.
  const chosen = getDraft(`${key}:target`);
  const target = h('select', { 'aria-label': 'Send back to' }, targets.map((s) => h('option', { value: s, selected: s === chosen ? true : null }, stepLabel(s))));
  target.addEventListener('change', () => setDraft(`${key}:target`, target.value));
  // Route labels are authored text: read them with Object.keys so a label such as __proto__ stays a label.
  const routes = Object.keys(n.routes || {});
  const hasDefault = Array.isArray(n.default_route) && n.default_route.length > 0;
  const chosenRoute = () => { const p = getDraft(`${key}:route`); return routes.includes(p?.route) ? p.route : null; };
  const route = chosenRoute();
  const ready = !routes.length || hasDefault || route !== null;
  const gateBody = (action) => ({
    decision_id: n.decision_id, action,
    ...(action === 'approve' && chosenRoute() !== null ? { route: chosenRoute() } : {}),
    ...(action === 'send_back' ? { target_step: target.value } : {}),
    ...(note.value.trim() ? { note: note.value.trim() } : {}),
  });
  const decide = (b, action) => {
    // A form kept on screen while the operator worked may belong to a decision the server has since replaced.
    const live = desk().needs_you ?? (desk().grouped_needs || []).flatMap((g) => g.items || []);
    if (!live.some((m) => m.kind === 'workflow_gate' && needKey(m) === key)) {
      toast('This gate decision was replaced. Review the current one before deciding.', 'error');
      render();
      return;
    }
    m4Decision(b, key, `/api/workflow-runs/${enc(n.run_id)}/gates/${enc(n.step_key)}`, gateBody(action));
  };
  const accept = h('button', { type: 'button', class: 'btn btn-primary btn-sm', disabled: !ready }, 'Accept');
  accept.addEventListener('click', () => decide(accept, 'approve'));
  const stop = confirmBtn({ key: `gate-stop:${key}`, cls: 'btn btn-sm btn-danger', label: 'Stop run', armedLabel: 'Confirm stop',
    run: (b) => decide(b, 'stop') });
  if (routes.length) {
    const name = `route-${fingerprint(key)}`;
    const choice = (label, value, checked) => h('label', { class: 'choice route-choice' },
      h('input', { type: 'radio', name, value, checked, onchange: () => { setDraft(`${key}:route`, { route: value }); accept.disabled = false; } }), h('span', null, label));
    card.appendChild(h('fieldset', { class: 'routes' }, h('legend', null, 'Continue with'),
      !hasDefault ? h('p', { class: 'hint' }, 'Choose how to continue') : null,
      hasDefault ? h('label', { class: 'choice route-choice' },
        h('input', { type: 'radio', name, checked: route === null, onchange: () => { setDraft(`${key}:route`, null); } }),
        h('span', null, `Default (${n.default_route.join(', ')})`)) : null,
      routes.map((label) => choice(`${label} → ${n.routes[label].join(', ')}`, label, route === label))));
  }
  const feedback = h('label', { class: 'field' }, h('span', null, 'Feedback note'), note);
  card.appendChild(resultGate ? details(`gate-feedback:${key}`, Boolean(note.value), 'gate-feedback',
    'Add feedback', feedback) : feedback);
  if (resultGate && ui.formOpen.get(key) === 'send-back') feedback.closest('details').open = true;
  card.appendChild(decisionRow({
    primary: accept,
    secondary: formToggle(key, 'send-back', 'Send back…', 'btn btn-sm', !targets.length),
    destructive: stop,
  }));
  if (ui.formOpen.get(key) === 'send-back' && targets.length) {
    const send = h('button', { type: 'submit', class: 'btn btn-primary btn-sm' }, 'Send back');
    const cancel = h('button', { type: 'button', class: 'btn btn-ghost btn-sm', onclick: () => { ui.formOpen.delete(key); render(); } }, 'Cancel');
    const form = h('form', { class: 'inline-form', novalidate: true }, h('label', { class: 'field' }, h('span', null, 'Send back to'), target),
      h('div', { class: 'form-actions' }, cancel, send));
    form.addEventListener('submit', (e) => { e.preventDefault(); decide(send, 'send_back'); });
    card.appendChild(form);
  }
  return card;
}

export async function loadGateWorkflowName(label, id) {
  try {
    const data = await api('GET', `/api/workflows/${enc(id)}`);
    if (typeof data.workflow?.name !== 'string') throw new ApiError(0, 'unreachable', 'Missing workflow name in response.');
    label.textContent = data.workflow.name;
  } catch (err) {
    label.textContent = `${id} · Could not load workflow name: ${err.message}`;
    label.setAttribute('role', 'status');
  }
}

export function blockedMissionCard(n, key) {
  const task = taskById(n.task_id) || { id: n.task_id, code: n.code };
  const card = h('article', { class: 'card need need-blocked-mission', 'aria-label': `Blocked ${n.code}` },
    needHead('alert', 'Blocked mission', n),
    h('h3', null, h('button', { type: 'button', class: 'linkish', onclick: () => openTask(n.task_id) }, n.code), ' ', n.title),
    h('p', { class: 'pre' }, n.reason || 'The mission needs operator help.'));
  if (ui.done.has(key)) { card.appendChild(doneNote(ui.done.get(key))); return card; }
  const cancel = confirmBtn({ key: `blocked-cancel:${key}`, cls: 'btn btn-sm btn-danger', label: 'Cancel mission', armedLabel: 'Confirm cancel',
    run: (b) => act(b, () => cancelMissionRequest(n.task_id), 'Mission cancelled') });
  card.appendChild(decisionRow({
    primary: formToggle(key, 'fix', 'Fix and resume…', 'btn btn-primary btn-sm'),
    secondary: formToggle(key, 'send-back', 'Send back…', 'btn btn-sm', !n.session_id),
    destructive: cancel,
    more: [!fixedReviewTeam(task) ? formToggle(key, 'reassign', 'Give it to another agent…') : null,
      n.session_id ? [h('a', { class: 'btn btn-sm', href: `#/session/${enc(n.session_id)}` }, 'Answer'), terminalBtn(n.session_id, 'btn btn-sm', 'Open in terminal')] : null],
  }));
  const open = ui.formOpen.get(key);
  if (open === 'fix') card.appendChild(blockedRecoveryForm(task));
  if (open === 'send-back') {
    card.appendChild(noteForm({ key, name: 'send-back', label: 'What should change?', placeholder: 'Tell the agent what to do next.', submit: 'Send back', required: true,
      run: (text, btn) => act(btn, () => api('POST', `/api/tasks/${enc(n.task_id)}/action`, { action: 'follow_up', text }),
        (r) => REVIEW_FOLLOW_NOTES[followOutcome(r)].toast) }));
  }
  const panel = reassignPanel(key, task, () => ui.done.set(key, 'Reassigned.'));
  if (panel) card.appendChild(panel);
  return card;
}

export function recoveryFields(task) {
  return [
    h('label', { class: 'field' }, h('span', null, 'Workspace'),
      h('input', { name: 'workspace', value: wsPath(task.workspace), list: 'ws-options', required: true })),
    h('label', { class: 'field' }, h('span', null, 'Permissions'),
      h('select', { name: 'permissions' }, h('option', { value: '' }, 'Keep current permissions'),
        ['guarded', 'read-only', 'autopilot'].map((p) => h('option', { value: p }, permLabel(p))))),
  ];
}

export function blockedRecoveryForm(task) {
  const form = h('form', { class: 'form-grid' }, recoveryFields(task));
  const action = h('select', { name: 'action' }, h('option', { value: 'reopen' }, 'Reopen this mission'),
    task.owner_session ? h('option', { value: 'follow_up' }, 'Follow up with its current agent') : null);
  const note = h('textarea', { name: 'note', rows: 2, value: 'Resume after workspace repair.' });
  const send = h('button', { type: 'submit', class: 'btn btn-primary btn-sm' }, 'Apply recovery');
  form.append(h('label', { class: 'field' }, h('span', null, 'Recovery action'), action),
    h('label', { class: 'field' }, h('span', null, 'Follow-up instructions'), note),
    h('p', { class: 'hint' }, 'Reopen preserves this mission and starts a fresh assignment (manual missions still need Start). Follow up resumes the current owner, or creates a follow-up mission if that assignment has ended.'), send);
  form.addEventListener('submit', (e) => {
    e.preventDefault();
    const permissions = formValue(form, 'permissions');
    act(send, () => api('POST', `/api/tasks/${enc(task.id)}/action`, {
      action: action.value, workspace: formValue(form, 'workspace'),
      ...(action.value === 'follow_up' ? { text: note.value.trim() } : {}),
      ...(permissions ? { permissions } : {}),
    }), 'Recovery applied');
  });
  const project = (desk().workspaces || []).find((w) => normPath(w.path) === normPath(wsPath(task.workspace)));
  const grant = project ? projectDirsEditor(project) : h('p', { class: 'hint' }, 'Choose an existing project under Projects to grant extra directories.');
  return h('div', { class: 'stack' }, form, grant);
}

export function watchBudgetCard(n, key) {
  const card = h('article', { class: 'card need need-watch-budget', 'aria-label': 'Assistant check-in limit' },
    needHead('pause', 'Check-in limit', n),
    h('p', null, `The assistant paused after ${n.limit} automatic check-ins in the rolling hour and a further matching change arrived. ${n.skipped} skipped so far; skipped check-ins are not replayed.`),
    h('p', { class: 'hint' }, 'Allow 10 more starts another fixed batch of automatic check-ins. It does not approve anything the assistant asks to do.'),
    technicalDetails('Technical details', [h('p', null, n.detail || '')]));
  if (ui.done.has(key)) { card.appendChild(doneNote(ui.done.get(key))); return card; }
  const allow = h('button', { type: 'button', class: 'btn btn-primary btn-sm' }, 'Allow 10 more');
  allow.addEventListener('click', () => m4Decision(allow, key, '/api/watches/budget/acknowledge', { decision_id: n.decision_id }));
  const keep = h('button', { type: 'button', class: 'btn btn-sm' }, 'Keep paused');
  keep.addEventListener('click', () => {
    if (!card.querySelector('.kept-paused')) card.appendChild(h('p', { class: 'kept-paused', role: 'status' },
      'Kept paused. Check-ins stay paused until you allow more.'));
  });
  card.appendChild(decisionRow({ primary: allow, secondary: keep }));
  return card;
}

