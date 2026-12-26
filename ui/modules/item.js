import { $, act, agentById, api, desk, details, emptyEl, enc, expandable, firstLine, h, icon, inboxHref, isLong, loadingEl, md, plural, reconcile, sessionById, setSig, sigOf, store, taskById, taskCode, timeEl, toMs, truncate, ui } from './core.js';
import { humanAssignee, isHumanTask, openTask, reopenControl } from './work.js';
import { outcomeText, statusKindFor, taskItem } from './overview.js';
import { sourceCard } from './promote.js';
import { statusPill } from './components.js';
import { loadConnections, workspaceIdForPath } from './connections.js';
import { openLinkItemDialog } from './github-board.js';
import { COPY, ITEM } from './copy.js';

// The three writeback states in the manager's words. The server sends the same words as `label`; these are the fallback.
export const WRITEBACK_WORDS = {
  saved: 'Accepted · saved to GitHub',
  pending: 'Accepted · GitHub update pending (retrying)',
  failed: 'Accepted · GitHub update failed. Needs you.',
};

// What differs when someone edited the Result field on GitHub: which field, what Krino holds, and that GitHub holds something else.
export function conflictDetails({ field_name: field, result, result_clipped: clipped }) {
  return h('div', { class: 'tracker-conflict', 'data-tracker': 'conflict' },
    h('p', null, h('strong', null, 'Someone changed the field '), h('span', { 'data-tracker': 'conflict-field' }, `“${field || 'Result'}”`), ' on GitHub. Krino did not overwrite it.'),
    h('p', null, h('span', { class: 'muted' }, clipped ? 'Krino’s accepted result (preview): ' : 'Krino’s accepted result: '), h('span', { class: 'pre', 'data-tracker': 'conflict-ours' }, result || 'No result text.')),
    h('p', null, h('span', { class: 'muted' }, 'On GitHub: '), 'a different value.'),
    h('p', { class: 'hint' }, 'To fix it, put back the value the field had before Krino’s first attempt (clear it only if it was empty), or set it to exactly the accepted result yourself. Then retry. The acceptance here stays as it is.'));
}

// One deliberate retry of the GitHub update. It never reruns the work.
export function retryWriteback(taskId) {
  return api('POST', `/api/tasks/${enc(taskId)}/tracker/retry`);
}

// The retry answers with the state it reached. A retry that comes straight back failed is not a success.
export const retryNote = (r) => (r?.tracker?.writeback?.state === 'failed' ? 'The GitHub update failed again.' : 'Retrying the GitHub update.');

// The item conversation: everything about one result in one place. Every entry in the thread is drawn by
// the same `conversationMessage` component, so the thread reads the same whatever runs underneath it and
// one attempt or five never change how it looks. Attempts are compact cards (who, when, a plain outcome,
// evidence); raw prompts, system notices and run logs sit behind an explicit Details control.
//
// Accepted / reopened / attempt counts come only from the server's `acceptance` projection on the task
// and from GET /api/tasks/{id}/attempts. Nothing here decides what "accepted" means.

export const itemPage = { id: null, detail: null, attempts: null, tracker: null, loading: false, error: null, seq: 0, lastLoad: 0, seen: '', head: null, headSig: '' };

const ATTEMPT_OUTCOME = {
  running: 'Working on it.',
  succeeded: 'Finished and reported a result.',
  failed: 'Did not finish. It stopped with a problem.',
  cancelled: 'Stopped before it finished.',
};
const KIND_LABEL = { attempt: 'Attempt', message: 'Message', notice: 'Update', acceptance: 'Decision', request: 'Request' };

const line = (s, n = 200) => truncate(firstLine(s), n);

// The one message component. `kind` only picks a label and a data attribute; the layout is the same
// for every entry. `actions` is a slot for per-message controls added by other features.
export function conversationMessage({ key, kind, who, whoHref, at, summary, evidence, body, extra, details: more, detailsLabel = 'Details', actions, label }) {
  const head = h('div', { class: 'item-msg-head' },
    icon(kind === 'message' ? 'message' : kind === 'acceptance' ? 'check' : 'bot', 'ico-sm'),
    who ? (whoHref ? h('a', { class: 'who', href: whoHref }, who) : h('span', { class: 'who' }, who)) : null,
    h('span', { class: 'chip chip-outline' }, label || KIND_LABEL[kind] || 'Update'),
    at ? timeEl(at) : null);
  return h('article', { class: 'feed-item item-msg', 'data-msg-kind': kind, ...(key ? { 'data-msg': key } : {}) },
    head,
    summary ? h('p', { class: 'item-msg-summary', 'data-msg-part': 'summary' }, summary) : null,
    evidence ? h('p', { class: 'item-msg-evidence', 'data-msg-part': 'evidence' }, h('span', { class: 'muted' }, 'Evidence: '), evidence) : null,
    body ? h('div', { class: 'feed-body' }, expandable(md(body), `item-body:${key}`, isLong(body, 6, 480))) : null,
    extra || null,
    more ? details(`item-more:${key}`, false, 'item-msg-details', detailsLabel, h('div', { class: 'stack item-msg-more', 'data-msg-part': 'details' }, more)) : null,
    h('div', { class: 'item-msg-actions', 'data-msg-actions': key || '' }, actions || null));
}

function responsible(t) {
  if (isHumanTask(t)) return t.assigned_to ? humanAssignee(t) : 'You';
  return t.agent_name || agentById(t.agent_id)?.name || sessionById(t.owner_session)?.agent_name || 'An agent';
}

// An attempt records no actor and no conversation of its own in the data this page reads, so its card names no
// one and links to no conversation; the current assignee and conversation live in the item header.
function attemptEntry(t, a, latest, evidenceCount) {
  const done = a.status === 'succeeded';
  // Only text the attempt itself recorded is attributed to it. Legacy attempt rows are NULL, so the item's own result
  // (the one the Inbox review shows) appears on the latest attempt as the item's result on record, never as the attempt's.
  const result = String(a.result || '').trim();
  const itemResult = done && latest && !result ? String(t.result || '').trim() : '';
  const sentence = done && !result ? 'Finished.' : ATTEMPT_OUTCOME[a.status] || 'No outcome was recorded.';
  const evidence = done ? (line(result).replace(/^#{1,6}\s+/, '') || (latest && evidenceCount ? plural(evidenceCount, 'evidence file') : '') || 'No result recorded for this attempt.') : '';
  const onRecord = itemResult ? h('div', { class: 'item-record', 'data-msg-part': 'item-result' },
    h('p', { class: 'item-record-label' }, 'Result on record for this item'),
    h('div', { class: 'feed-body' }, expandable(md(itemResult), `item-record:${a.id}`, isLong(itemResult, 6, 480)))) : null;
  const more = [
    h('p', { class: 'hint' }, [`Attempt ${a.attempt_no}`, a.run_id != null ? `run ${a.run_id}` : '', a.status,
      a.ended_at ? '' : 'still open'].filter(Boolean).join(' · ')),
    h('p', { class: 'hint' }, 'Started ', timeEl(a.started_at), a.ended_at ? [' · ended ', timeEl(a.ended_at)] : null),
    result ? h('div', null, h('strong', null, 'Full result'), md(result)) : null,
    a.error ? h('div', null, h('strong', null, 'Error text'), h('pre', { class: 'pre' }, a.error)) : null,
  ];
  const draft = latest && done && t.status === 'done' && t.acceptance?.reopened === true && !t.acceptance?.accepted;
  return { at: a.ended_at || a.started_at, order: 1, node: () => conversationMessage({
    key: `attempt:${a.id}`, kind: 'attempt', at: a.ended_at || a.started_at,
    summary: sentence, evidence,
    body: done && result && result !== evidence ? result : '', extra: onRecord, details: more,
    label: draft ? ITEM.draftChip : undefined }) };
}

// A quiet divider before each attempt of an item that has more than one. If the item was reopened between the
// previous attempt and this one, the divider carries the direction it was reopened with.
function attemptDivider(a, prev, history) {
  const row = history.filter((r) => r.reopened_at && toMs(r.reopened_at) <= toMs(a.started_at) && (!prev || toMs(r.reopened_at) > toMs(prev.started_at))).pop();
  const direction = String(row?.reopen_direction || '').trim();
  const text = !row ? ITEM.attempt(a.attempt_no) : direction ? ITEM.reopenedWith(a.attempt_no, truncate(direction, 120)) : ITEM.reopened(a.attempt_no);
  return { at: a.started_at, order: 0, node: () => h('div', { class: 'item-divider', role: 'separator', 'data-msg-kind': 'divider', 'data-attempt': String(a.attempt_no) }, h('span', null, text)) };
}

// A message in the mission's team thread. A system notice is mail the server marks as written by the system
// (`from: "system"`, for example "Routine result: ..."): it stays in the thread, but its text sits behind Details.
function mailEntry(m) {
  const system = m.from === 'system';
  const who = typeof m.from === 'string' && m.from ? (m.from === 'operator' ? 'You' : m.from) : 'Someone';
  if (system) {
    return { at: m.at, order: 2, node: () => conversationMessage({ key: `mail:${m.id}`, kind: 'notice', who: 'Krino', at: m.at,
      summary: m.subject ? line(m.subject, 120) : 'An update was recorded.',
      details: [m.body ? md(m.body) : h('p', { class: 'hint' }, 'No further text.')] }) };
  }
  return { at: m.at, order: 2, node: () => conversationMessage({ key: `mail:${m.id}`, kind: 'message', who, whoHref: m.from_session ? `#/session/${enc(m.from_session)}` : '',
    at: m.at, summary: m.subject || '', body: m.body }) };
}

function acceptanceEntries(history) {
  const out = [];
  history.forEach((row, i) => {
    const outcome = line(outcomeText(row));
    out.push({ at: row.accepted_at, order: 3, node: () => conversationMessage({ key: `accepted:${i}`, kind: 'acceptance', who: row.accepted_by || 'A reviewer',
      at: row.accepted_at, summary: 'Accepted the outcome.', evidence: outcome,
      details: row.result ? [h('strong', null, 'Recorded result'), md(row.result)] : null }) });
    if (row.reopened_at) {
      const why = { not_achieved: 'A later review found it not achieved, so the acceptance was withdrawn.', reaccepted: 'A newer decision replaced this one.' }[row.ended_reason]
        || 'The item was reopened. This outcome stays on record.';
      out.push({ at: row.reopened_at, order: 3, node: () => conversationMessage({ key: `reopened:${i}`, kind: 'acceptance', who: 'Krino', at: row.reopened_at, summary: why }) });
    }
  });
  return out;
}

export function threadEntries(t, attempts, mail) {
  const entries = [];
  const list = attempts?.attempts || [];
  const evidenceCount = (itemPage.detail?.evidence || []).length;
  const history = attempts?.history || [];
  list.forEach((a, i) => {
    if (list.length > 1) entries.push(attemptDivider(a, list[i - 1], history));
    entries.push(attemptEntry(t, a, i === list.length - 1, evidenceCount));
  });
  for (const m of mail || []) entries.push(mailEntry(m));
  entries.push(...acceptanceEntries(history));
  return entries.sort((a, b) => ((toMs(a.at) || 0) - (toMs(b.at) || 0)) || a.order - b.order);
}

// The item's state in one semantic word, from the same projection the project overview uses.
// The word follows taskItem's section and planned state, and the same conversation state its sentence reads.
function statusBadge(t, item) {
  return statusPill(statusKindFor(t, item), { 'data-item': 'status' });
}

// Start is the same explicit action as the mission dialog's Start: it never runs on its own.
function startButton(t) {
  if (isHumanTask(t) || t.owner_session || !(t.status === 'open' || (t.status === 'blocked' && !t.auto))) return null;
  const b = h('button', { type: 'button', class: 'btn btn-primary btn-sm', 'data-item': 'start' }, icon('play'), ITEM.start);
  b.addEventListener('click', () => act(b, () => api('POST', `/api/tasks/${enc(t.id)}/action`, { action: 'start' }), `${t.code || taskCode(t.id)} starting`)
    .then((r) => { if (r) { itemPage.lastLoad = 0; loadItem(); } }));
  return b;
}

// The one primary action for the title bar, following the state. Start wins; otherwise the Inbox review hand-off.
function primaryAction(t) {
  const start = startButton(t);
  if (start) return start;
  const acc = t.acceptance || {};
  if (t.status === 'done' && !acc.accepted) return h('a', { class: 'btn btn-sm btn-primary', 'data-item': 'review', href: inboxHref(t.workspace),
    // The same scoped hand-off as the project's "Open in Inbox": this item's project, not the one before it.
    onclick: (e) => { e.currentTarget.href = inboxHref(t.workspace); ui.inboxScope = t.workspace; } }, ITEM.review);
  return null;
}

function stateCard(t) {
  const acc = t.acceptance || {};
  const sentence = taskItem(t)?.sentence || '';
  const lines = [];
  if (acc.accepted) {
    lines.push(h('p', { 'data-item': 'accepted' }, h('strong', null, 'Accepted'), acc.accepted_by ? ` by ${acc.accepted_by}` : '', acc.accepted_at ? [' · ', timeEl(acc.accepted_at)] : null,
      line(outcomeText(acc.accepted_outcome)) ? [': ', line(outcomeText(acc.accepted_outcome))] : null));
  } else if (acc.reopened) {
    const earlier = acc.earlier_accepted_outcome || {};
    const draft = t.status === 'done';
    lines.push(h('p', { 'data-item': 'reopened', 'data-reopened': draft ? 'draft' : 'working' },
      h('strong', null, draft ? ITEM.reopenedDraft : ITEM.reopenedWorking), ' ', ITEM.earlierOnRecord,
      line(outcomeText(earlier)) ? [': ', line(outcomeText(earlier))] : '.'));
  }
  const n = Number(acc.attempt_count) || 0;
  const wb = acc.accepted ? itemPage.tracker?.writeback : null;
  if (wb && WRITEBACK_WORDS[wb.state]) {
    lines.push(h('p', { 'data-item': 'writeback', 'data-writeback': wb.state }, wb.label || WRITEBACK_WORDS[wb.state]));
    if (wb.state === 'failed') {
      if (wb.conflict) lines.push(conflictDetails({ field_name: itemPage.tracker.result_field?.name, result: wb.value, result_clipped: wb.value_clipped }));
      else if (wb.last_error) lines.push(h('p', { class: 'hint', 'data-item': 'writeback-error' }, wb.last_error));
      const btn = h('button', { type: 'button', class: 'btn btn-sm', 'data-item': 'writeback-retry' }, 'Retry GitHub update');
      btn.addEventListener('click', () => act(btn, () => retryWriteback(t.id), retryNote).then((r) => { if (r) { itemPage.lastLoad = 0; loadItem(); } }));
      lines.push(btn);
    }
  }
  return h('section', { class: 'item-state', 'data-item': 'state' },
    sentence ? h('div', { class: 'item-state-row' }, h('p', { 'data-item': 'sentence' }, sentence)) : null,
    ...lines,
    n ? h('p', { class: 'hint', 'data-item': 'attempts' }, `${plural(n, 'attempt')} so far. They are all part of this one item.`) : null,
    // Reopening an accepted item is deliberate: a second click, and its accepted outcome stays on record.
    acc.accepted ? h('div', { class: 'item-state-actions', 'data-item': 'reopen' },
      reopenControl(t, `${taskCode(t.id)} reopened`, () => { itemPage.lastLoad = 0; loadItem(); })) : null);
}

// The More menu: the item's other actions. Its GitHub entry links this item to a GitHub Projects item on a linked board.
function moreMenu(t, project) {
  const menu = h('details', { class: 'item-more-menu', 'data-item': 'more' },
    h('summary', { class: 'btn btn-sm btn-quiet', 'aria-label': ITEM.menu, title: ITEM.menu }, '⋯'),
    h('div', { class: 'item-more-list', role: 'menu' },
      h('button', { type: 'button', role: 'menuitem', 'data-item': 'manage', onclick: () => { menu.open = false; openTask(t.id); } }, ITEM.manage),
      t.owner_session ? h('a', { role: 'menuitem', 'data-item': 'conversation', href: `#/session/${enc(t.owner_session)}`, onclick: () => { menu.open = false; } }, ITEM.openConversation) : null,
      h('button', { type: 'button', role: 'menuitem', 'data-item': 'link-github', onclick: () => { menu.open = false; void openLinkItem(t); } }, 'Link to GitHub item…')));
  return menu;
}

async function openLinkItem(t) {
  const linked = (await loadConnections(workspaceIdForPath(t.workspace))).filter((c) => c.status === 'active' && c.board);
  openLinkItemDialog(t, itemPage.tracker, { connections: linked, onDone: () => { itemPage.lastLoad = 0; loadItem(); } });
}

function itemHead(t, code, project, item) {
  const intended = line(t.done_when);
  const titleBar = h('div', { class: 'item-titlebar' },
    h('div', { class: 'item-title' }, h('span', { class: 'chip chip-code' }, code), h('h1', { 'data-item': 'title' }, t.title || 'Untitled mission')),
    statusBadge(t, item),
    h('div', { class: 'item-head-actions' }, primaryAction(t), moreMenu(t, project)));
  return h('div', { class: 'item-head' }, titleBar,
    h('p', { class: 'ov-meta item-meta' }, h('span', { 'data-item': 'who' }, `Assigned to ${responsible(t)}`),
      project ?  [h('span', { class: 'sep', 'aria-hidden': 'true' }, '·'), h('a', { href: `#/projects/${enc(project.id)}` }, project.name || 'Project')] : null),
    intended ? h('p', { class: 'ov-line item-intended', 'data-item': 'intended' }, h('span', { class: 'muted' }, `${COPY.goal}: `), intended) : null,
    stateCard(t));
}

function projectOf(t) {
  return (desk().workspaces || []).find((w) => w.path === t.workspace) || null;
}

export function renderItem() {
  const box = $('#item-detail');
  if (!itemPage.id || !box) return;
  const t = itemPage.detail?.task || taskById(itemPage.id);
  if (!t) {
    if (setSig(box, sigOf('missing', itemPage.error?.message))) {
      box.replaceChildren(itemPage.error
        ? emptyEl('alert', itemPage.error.status === 404 ? 'There is no item here.' : 'Could not load this item.', itemPage.error.message,
          h('button', { type: 'button', class: 'btn btn-sm', onclick: loadItem }, 'Try again'))
        : loadingEl('Loading the item…'));
    }
    if (!itemPage.loading && !itemPage.error) loadItem();
    return;
  }
  if (itemPage.attempts && !itemPage.loading && itemPage.seen !== seenState(itemPage.id)) loadItem();
  const project = projectOf(t);
  $('#item-back').setAttribute('href', project ? `#/projects/${enc(project.id)}` : '#/missions');
  $('#item-back-label').textContent = project ? (project.name || 'Project') : 'Missions';
  const mail = (itemPage.detail?.messages || []).filter((m) => m.to_task != null || m.to_session || m.from === 'system');
  const entries = threadEntries(t, itemPage.attempts, mail);
  const sig = sigOf(t, itemPage.attempts, mail, itemPage.tracker, itemPage.detail?.evidence, itemPage.error?.message, !!itemPage.detail, !!itemPage.attempts, sessionById(t.owner_session)?.state, sessionById(t.source_session_id)?.id);
  if (!setSig(box, sig)) { poll(); return; }
  const code = t.code || taskCode(t.id);
  // The header is rebuilt only when what it shows changes, so a click on its links is never lost to a repaint.
  const item = taskItem(t);
  const own = sessionById(t.owner_session);
  const headSig = sigOf(t.id, t.title, code, t.status, t.auto, t.ready, t.owner_session, t.done_when, t.acceptance, t.assigned_to, t.agent_id, t.agent_name,
    t.workspace, project?.id, project?.name, item?.section, item?.planned, item?.sentence, own?.state, own?.agent_name, itemPage.tracker);
  if (!itemPage.head || itemPage.headSig !== headSig) {
    itemPage.headSig = headSig;
    itemPage.head = itemHead(t, code, project, item);
  }
  const brief = t.brief ? [h('strong', null, 'Original request'), expandable(md(t.brief), `item-brief:${t.id}`, isLong(t.brief, 14, 1400))] : null;
  const thread = h('div', { class: 'feed message-thread item-thread', 'data-item': 'thread' });
  reconcile(thread, entries.length
    ? entries.map((e, i) => ({ key: `e:${i}:${sigOf(e.at, e.order)}`, sig: sigOf(e.at, e.order, i), render: e.node }))
    : [{ key: 'empty', sig: 'empty', render: () => h('p', { class: 'empty empty-sm' }, itemPage.attempts || itemPage.error ? 'Nothing has happened on this item yet.' : 'Loading…') }]);
  // replaceChildren turns a null argument into the text "null", so drop the absent parts.
  const rest = [
    ...sourceCard(t),
    itemPage.error ? h('p', { class: 'hint hint-warn', role: 'status' }, `Could not refresh this item: ${itemPage.error.message}`, ' ',
      h('button', { type: 'button', class: 'btn btn-sm', onclick: loadItem }, 'Try again')) : null,
    h('section', { class: 'item-conversation', 'aria-label': 'Conversation' }, thread,
      brief ? details(`item-request:${t.id}`, false, 'item-msg-details item-request', 'Details: the original request', h('div', { class: 'stack' }, brief)) : null)].filter(Boolean);
  if (box.firstElementChild === itemPage.head) {
    while (box.lastElementChild !== itemPage.head) box.lastElementChild.remove();
    box.append(...rest);
  } else box.replaceChildren(itemPage.head, ...rest);
  if (!itemPage.loading && Date.now() - itemPage.lastLoad > 5000) loadItem();
}

function poll() { if (!itemPage.loading && Date.now() - itemPage.lastLoad > 5000) loadItem(); }

// What the desk says about this item right now; when it changes, the attempts are stale and are read again.
const seenState = (id) => { const t = taskById(id); return t ? `${t.status}:${t.updated_at}:${t.result || ''}` : ''; };

export async function loadItem() {
  const id = itemPage.id;
  if (!id || itemPage.loading || store.authFailed) return;
  const seq = ++itemPage.seq;
  itemPage.seen = seenState(id);
  itemPage.loading = true;
  try {
    const [detail, attempts, tracker] = await Promise.all([api('GET', `/api/tasks/${enc(id)}`), api('GET', `/api/tasks/${enc(id)}/attempts`),
      api('GET', `/api/tasks/${enc(id)}/tracker`).then((r) => r?.tracker || null, () => null)]);
    if (seq !== itemPage.seq || itemPage.id !== id) return;
    itemPage.detail = detail;
    itemPage.attempts = attempts;
    itemPage.tracker = tracker?.linked ? tracker : null;
    itemPage.error = null;
    if (detail?.task) ui.taskCache.set(String(detail.task.id), detail.task);
  } catch (err) {
    if (seq === itemPage.seq && itemPage.id === id) itemPage.error = err;
  } finally {
    if (seq === itemPage.seq && itemPage.id === id) {
      itemPage.loading = false;
      itemPage.lastLoad = Date.now();
      renderItem();
    }
  }
}

export function enterItem(id) {
  if (itemPage.id !== String(id)) {
    itemPage.seq++;
    Object.assign(itemPage, { id: String(id), detail: null, attempts: null, tracker: null, loading: false, error: null, lastLoad: 0, head: null, headSig: '' });
    $('#item-detail').dataset.sig = '';
  }
  renderItem();
  loadItem();
}

export function leaveItem() {
  itemPage.seq++;
  Object.assign(itemPage, { id: null, detail: null, attempts: null, loading: false, error: null, lastLoad: 0, head: null, headSig: '' });
}

export const itemHref = (id) => `#/item/${enc(id)}`;
