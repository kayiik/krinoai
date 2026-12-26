import { agentById, plainProgress, desk, inboxHref, ui, details, firstLine, h, icon, inProject, plural, serverNow, sessionById, setSig, sigOf, taskCode, timeEl, toMs, truncate } from './core.js';
import { INBOX_FILTERS, isLimit, needFolder, needInProject, needKind } from './inbox.js';
import { isHumanTask, humanAssignee, missionRows, reviewedLead } from './work.js';
import { setProject } from './shell.js';
import { COPY, STATUS } from './copy.js';
import { statusPill } from './components.js';

// The project overview is a projection over what already exists: the project's missions, their
// owning conversations, the latest verdict and the Inbox cards. Nothing here is stored, and a
// mission lands in exactly one section.
//
// Section rules (first match wins):
//   hidden          cancelled missions
//   Accepted        the server says so (`task.acceptance.accepted`); this file never decides it
//   Ready for review done but not yet reviewed (including a result whose last verdict was not
//                   achieved), or a reviewed workflow run waiting on a decision
//   Active          an agent holds it (status active with a live owner conversation), or a person
//                   marked their own item in progress, or a reviewed workflow run is running
//   Planned         everything else still open: blocked, queued, unassigned or not started
export const SECTIONS = [
  { id: 'active', title: 'In progress', empty: 'Nothing is underway right now.' },
  { id: 'planned', title: 'Planned', empty: 'Nothing is planned.' },
  { id: 'review', title: 'Ready for review', empty: 'Nothing is waiting for your review.' },
  { id: 'accepted', title: 'Accepted', empty: 'Nothing has been accepted yet.' },
];

const SECTION_DEFAULT_OPEN = { active: true, planned: true, review: true, accepted: false };
const PLANNED_KIND = { queued: 'queued', blocked: 'blocked', failed: 'failed' };

const line = (s, n = 160) => truncate(firstLine(s), n);
const declaresCriteria = (t) => Array.isArray(t.criteria) && t.criteria.length > 0;
// An accepted outcome's own words, unless it is only a bare status word ("completed"); then the result text.
export const outcomeText = (o) => (/^(completed|complete|done|partial|success|succeeded|finished)\.?$/i.test(String(o?.outcome || '').trim()) ? o?.result || o?.outcome : o?.outcome || o?.result);
const pinned = (t) => (t.acceptance?.latest_verdict?.evidence_artifact_versions || []).length;

// The server's acceptance projection (`task.acceptance`) is the only definition of accepted. Nothing
// here derives it from status, the reviewed flag or a verdict.
export const isAccepted = (t) => t.acceptance?.accepted === true;

function intended(t) {
  const criteria = declaresCriteria(t) ? t.criteria.map((c) => c.text).filter(Boolean).join('; ') : '';
  return line(t.done_when || criteria || t.brief);
}

function responsible(t, fallback = '') {
  if (isHumanTask(t)) return t.assigned_to ? humanAssignee(t) : 'You';
  return t.agent_name || agentById(t.agent_id)?.name || sessionById(t.owner_session)?.agent_name || fallback;
}

// One row for a reviewed workflow run (its attempts already collapse into the run).
function runItem(r) {
  const lead = reviewedLead(r) || 'Lead';
  const base = { key: `run:${r.run_id}`, title: r.title || 'Untitled mission', code: '', who: lead,
    intended: line(r.done_when), evidence: '', accepted: '', href: `#/workflow-run/${encodeURIComponent(r.run_id)}`, run: r, updated: r.updated_at };
  if (r.status === 'cancelled') return null;
  if (r.status === 'completed') return { ...base, section: 'accepted', sentence: 'Reviewed and approved.', accepted: 'Approved after independent review.' };
  if (r.status === 'gate' || (r.stage === 'decision' && r.status === 'awaiting_human')) {
    return { ...base, section: 'review', sentence: 'The review is done. It is waiting for your decision.' };
  }
  if (['blocked', 'paused', 'failed'].includes(r.status)) return { ...base, section: 'planned', planned: 'blocked', sentence: 'Stopped. It needs someone to look at it.' };
  if (r.status === 'pending') return { ...base, section: 'planned', planned: 'queued', sentence: 'Queued. It starts soon.' };
  const reviewer = agentById(r.reviewer)?.name || r.reviewer || 'The reviewer';
  return { ...base, section: 'active', sentence: r.stage === 'review' ? `${reviewer} is checking the result.` : `${lead} is working on it.` };
}

export function taskItem(t) {
  const code = t.code || taskCode(t.id);
  const base = { key: `task:${t.id}`, id: t.id, title: t.title || line(t.brief) || 'Untitled mission', code, who: responsible(t),
    intended: intended(t), evidence: '', accepted: '', task: t, updated: t.updated_at };
  if (t.status === 'cancelled') return null;
  // The real result text reads better than the outcome word ("completed"); the word is only the fallback.
  const outcome = line(t.result || t.outcome);
  if (isAccepted(t)) {
    const acc = t.acceptance;
    return { ...base, section: 'accepted', sentence: 'Accepted.', accepted: line(outcomeText(acc.accepted_outcome)) || outcome || 'Accepted.',
      acceptedAt: acc.accepted_at, acceptedBy: acc.accepted_by || '' };
  }
  if (t.status === 'done') {
    const refused = t.acceptance?.latest_verdict?.verdict === 'not_achieved';
    const files = pinned(t);
    return { ...base, section: 'review', evidence: outcome || (files ? plural(files, 'evidence file') : ''),
      sentence: refused ? 'The last review found it not achieved. Decide what happens next.' : 'The result is ready for your review.' };
  }
  const own = sessionById(t.owner_session);
  if (t.status === 'active') {
    if (isHumanTask(t)) return { ...base, section: 'active', who: responsible(t, 'You'), sentence: `In progress with ${t.assigned_to || 'you'}.`, evidence: line(t.note) };
    if (own && own.state !== 'stopped') {
      const asking = own.state === 'needs_you';
      const doing = line(plainProgress(own.activity), 120);
      return { ...base, section: 'active', who: responsible(t, own.agent_name || 'An agent'),
        sentence: `${asking ? 'Waiting for your answer.' : doing ? `${doing}.`.replace(/\.\.$/, '.') : 'Working on it.'}`, evidence: line(t.note) || (asking ? doing : '') };
    }
    // Right after a reopen the cached conversations are not refreshed yet: a recently updated active item
    // whose conversation is not loaded is starting, not stopped.
    if (!own && t.owner_session != null && serverNow() - (toMs(t.updated_at) || 0) < 120000) {
      return { ...base, section: 'active', who: responsible(t, 'An agent'), sentence: 'Starting. An agent is picking it up.', evidence: line(t.note) };
    }
    return { ...base, section: 'planned', planned: 'blocked', who: responsible(t, 'No one yet'), sentence: 'Its work stopped before it finished. It needs someone to restart it.', evidence: line(t.note) };
  }
  const waiting = Array.isArray(t.waiting_on) ? t.waiting_on : [];
  if (t.status === 'blocked' || waiting.length) {
    return { ...base, section: 'planned', planned: 'blocked', sentence: waiting.length ? `Blocked. It waits on ${waiting.map(taskCode).join(', ')}.` : 'Blocked. Something has to change before it can continue.', evidence: line(t.note) };
  }
  if (t.ready && t.auto) return { ...base, section: 'planned', planned: 'queued', who: base.who || 'Default agent', sentence: 'Queued. It starts soon.' };
  if (!isHumanTask(t) && !base.who) return { ...base, section: 'planned', planned: 'unassigned', who: 'No one yet', sentence: 'Nobody is assigned yet.' };
  return { ...base, section: 'planned', planned: 'not started', sentence: `${COPY.planned}.` };
}

// The one status mapping every list, row, dialog, count and item page uses. It mirrors taskItem: acceptance is the
// server's flag, an item waiting on the manager is never Working, and a stopped or unowned item is not Working.
export function statusKindFor(t, item) {
  if (t.status === 'cancelled') return 'cancelled';
  if (item?.section === 'review') return 'review';
  if (item?.section === 'accepted') return 'accepted';
  if (item?.section === 'active') {
    const own = sessionById(t.owner_session);
    if (!isHumanTask(t) && own?.state === 'needs_you') return 'needs';
    return 'working';
  }
  // Needs you means an action by the current manager: an open item of theirs, never another person's assignment.
  if (t.status === 'open' && isHumanTask(t) && !t.assigned_to && item?.planned !== 'blocked') return 'needs';
  return PLANNED_KIND[item?.planned] || 'planned';
}
export const taskStatusKind = (t) => statusKindFor(t, taskItem(t));

const SECTION_KIND = { active: 'working', review: 'review', accepted: 'accepted', planned: 'planned' };
const itemKind = (item) => (item.task ? statusKindFor(item.task, item) : item.planned ? PLANNED_KIND[item.planned] || 'planned' : SECTION_KIND[item.section]);
// A row shows a pill when its state is not already what its group says.
const rowPill = (item) => (item.planned || itemKind(item) !== SECTION_KIND[item.section] ? statusPill(itemKind(item)) : null);

// Rows for the project overview. A child task is part of its parent's work, a workflow step is part
// of its run: neither is an item of its own.
export function overviewItems(missions, runs = []) {
  const items = [];
  let cancelled = 0;
  const seen = new Set();
  const liveRuns = new Set();
  const finished = [];
  const add = (item) => { if (item) items.push(item); else cancelled++; };
  for (const m of missionRows(missions)) {
    if (m.run_id) {
      seen.add(String(m.run_id));
      const row = runItem(m);
      // Only a reviewed run that is still a live row can hold a child; a finished or cancelled one cannot.
      if (row && row.section !== 'accepted') liveRuns.add(String(m.run_id));
      add(row);
    } else if (m.parent_id == null && m.workflow_step_run_id == null) {
      let item = taskItem(m);
      // Parts stay inside their parent's row; only the parent's own state decides its section.
      const parts = (missions || []).filter((c) => String(c.parent_id) === String(m.id) && c.status !== 'cancelled');
      if (item && ['active', 'planned'].includes(item.section) && parts.length) {
        const done = parts.filter((c) => c.status === 'done').length;
        item = { ...item, sentence: `${item.sentence} ${done} of ${parts.length} parts finished.` };
      }
      if (item && ['active', 'planned', 'review'].includes(item.section) && m.acceptance?.reopened) {
        item = { ...item, sentence: `${item.sentence} An earlier outcome was accepted and stays on record.` };
      }
      add(item);
    }
  }
  // Ordinary workflow runs are items too. A reviewed run is already a row, and a run that is evidence
  // for a mission belongs to that mission.
  const byId = new Map(runs.map((r) => [String(r.id), r]));
  const LIVE = ['pending', 'running', 'awaiting_human', 'blocked', 'paused', 'failed', 'gate'];
  // A child run is part of its parent's row only while that parent is a row here. A chained child starts
  // once its parent has finished, so it is usually a run of its own.
  const rollsUp = (r, hops = 0) => {
    if (r.parent_run_id == null || hops > 20) return false;
    const parent = byId.get(String(r.parent_run_id));
    if (liveRuns.has(String(r.parent_run_id))) return true;
    if (!parent) return false;
    return (parent.mission_id == null && LIVE.includes(parent.status)) || rollsUp(parent, hops + 1);
  };
  for (const r of runs) {
    // A child run is part of its parent run's row.
    if (seen.has(String(r.id)) || r.mission_id != null || rollsUp(r)) continue;
    // A finished process is not an acceptance: only a person's or delegated evaluator's verdict is.
    if (r.status === 'completed') finished.push({ id: r.id, title: plainRunTitle(r) });
    else add(plainRunItem(r));
  }
  return { items, cancelled, finished };
}

// One row for an ordinary workflow run that has not finished. A finished one has no verdict of its
// own, so it is only listed in a quiet note, never under Accepted.
function plainRunTitle(r) {
  const workflow = (desk().workflows || []).find((w) => w.id === r.workflow_id);
  return line(r.inputs?.title) || workflow?.name || 'Workflow run';
}

function plainRunItem(r) {
  const workflow = (desk().workflows || []).find((w) => w.id === r.workflow_id);
  const title = plainRunTitle(r);
  const base = { key: `wfrun:${r.id}`, title, code: '', who: 'Workflow', intended: line(r.inputs?.done_when || workflow?.description), evidence: '',
    accepted: '', href: `#/workflow-run/${encodeURIComponent(r.id)}`, updated: r.updated_at };
  if (r.status === 'cancelled') return null;
  if (r.status === 'gate') return { ...base, section: 'review', sentence: 'It reached a decision and is waiting for you.' };
  if (r.status === 'failed') return { ...base, section: 'planned', planned: 'failed', sentence: `Failed: ${line(r.error, 100) || 'no reason was recorded'}.`.replace(/\.\.$/, '.') };
  if (['blocked', 'paused'].includes(r.status)) return { ...base, section: 'planned', planned: 'blocked', sentence: 'Stopped. It needs someone to look at it.' };
  if (r.status === 'pending') return { ...base, section: 'planned', planned: 'queued', sentence: 'Queued. It starts soon.' };
  return { ...base, section: 'active', sentence: r.status === 'awaiting_human' ? 'Waiting for a person to finish a step.' : 'Running.' };
}

// Inbox cards that belong to this project, grouped the way the Inbox filters them.
// Cards whose folder is unknown stay in the scoped Inbox, so the strip counts them apart.
export function projectNeeds(project) {
  const all = (desk().needs_you || (desk().grouped_needs || []).flatMap((g) => g.items || [])).filter((n) => !isLimit(n));
  // An explicit project_id decides alone; cards without one match by their workspace or folder.
  const mine = all.filter((n) => (n.project_id != null ? n.project_id === project.id
    : n.workspace_id === project.id || needInProject(n, project, { strict: true })));
  const unplaced = all.filter((n) => n.project_id == null && n.workspace_id == null && !needFolder(n)).length;
  const known = INBOX_FILTERS.flatMap((f) => f.kinds || []);
  const groups = INBOX_FILTERS.filter((f) => f.kinds).map((f) => ({ id: f.id, cards: mine.filter((n) => f.kinds.includes(needKind(n))) }));
  groups.push({ id: 'other', cards: mine.filter((n) => !known.includes(needKind(n))) });
  return { groups: groups.filter((g) => g.cards.length), unplaced };
}

const NEED_COPY = {
  questions: (n) => `${plural(n, 'question')} for you to answer`,
  decisions: (n) => `${plural(n, 'decision')} waiting for you`,
  access: (n) => `${plural(n, 'access request')} to allow or refuse`,
  other: (n) => `${plural(n, 'other item')} waiting for you`,
  problems: (n) => `${plural(n, 'problem')} that need${n === 1 ? 's' : ''} a person`,
};
const needTitle = (n) => line(n.title || n.headline || n.summary || n.message || n.reason || n.session_name || 'Needs you', 90);

// A private project has no folder to pick, so its Inbox scope lasts for this visit only.
function openInbox(project) {
  if (project.managed) ui.inboxScope = project.path;
  else setProject(project.path);
}

function needsStrip(project, { groups, unplaced }, waiting = []) {
  const total = groups.reduce((sum, g) => sum + g.cards.length, 0) + waiting.length;
  return h('section', { class: 'ov-needs', 'aria-label': 'Needs you', 'data-ov-needs': total },
    h('div', { class: 'ov-needs-head' }, icon('alert', 'ico-sm'), h('h2', null, 'Needs you'), h('span', { class: 'count-pill' }, String(total))),
    total
      ? h('div', { class: 'ov-needs-cards' }, waiting.length ? h('article', { class: 'card ov-need', 'data-need-group': 'waiting' },
        h('strong', null, `${plural(waiting.length, 'mission')} waiting for you`),
        h('ul', { class: 'ov-need-list' }, waiting.slice(0, 3).map((i) => h('li', null, h('a', { href: `#/item/${encodeURIComponent(i.id)}` }, i.title)))),
        waiting.length > 3 ? h('p', { class: 'muted' }, `and ${waiting.length - 3} more`) : null) : null, groups.map((g) => h('article', { class: 'card ov-need', 'data-need-group': g.id },
        h('strong', null, NEED_COPY[g.id](g.cards.length)),
        h('ul', { class: 'ov-need-list' }, g.cards.slice(0, 3).map((n) => h('li', null, needTitle(n))),
          g.cards.length > 3 ? h('li', { class: 'muted' }, `and ${g.cards.length - 3} more`) : null),
        h('a', { class: 'btn btn-sm', href: inboxHref(project.path), onclick: (e) => { e.currentTarget.href = inboxHref(project.path); openInbox(project); } }, 'Open in Inbox'))))
      : unplaced ? null : h('p', { class: 'muted' }, 'Nothing needs you in this project.'),
    unplaced ? h('p', { class: 'hint ov-unplaced' }, `${plural(unplaced, 'more item')} not tied to a project ${unplaced === 1 ? 'is' : 'are'} waiting in the Inbox.`) : null);
}

function row(item) {
  const title = item.href
    ? h('a', { class: 'ov-title', href: item.href }, item.title)
    : h('a', { class: 'ov-title', href: `#/item/${encodeURIComponent(item.id)}`, 'data-ov': 'open' }, item.title);
  const facts = [];
  if (item.intended && item.section !== 'accepted') facts.push(h('p', { class: 'ov-line', 'data-ov': 'intended' }, h('span', { class: 'muted' }, `${COPY.goal}: `), item.intended));
  if (item.evidence && item.section !== 'accepted') facts.push(h('p', { class: 'ov-line', 'data-ov': 'evidence' }, item.evidence));
  if (item.section === 'accepted') {
    facts.push(h('p', { class: 'ov-line', 'data-ov': 'accepted' }, h('span', { class: 'muted' }, 'Accepted outcome: '), item.accepted,
      item.acceptedAt ? [' ', h('span', { class: 'muted' }, '· '), timeEl(item.acceptedAt)] : null));
  }
  return h('li', { class: 'ov-row', 'data-ov-item': item.key, 'data-ov-section': item.section, ...(item.planned ? { 'data-planned-state': item.planned } : {}) },
    h('div', { class: 'ov-row-head' }, item.code ? h('span', { class: 'tchip-code' }, item.code) : null, title,
      rowPill(item)),
    h('p', { class: 'ov-meta' }, h('span', { class: 'ov-who', 'data-ov': 'who' }, item.who || 'No one yet'), ' · ', h('span', { 'data-ov': 'sentence' }, item.sentence)),
    ...facts);
}

function section(def, items, project, earlier = 0) {
  const key = `ov:${project.id}:${def.id}`;
  const summary = [h('strong', null, def.title), ' ', h('span', { class: 'count-pill', 'data-ov-count': def.id }, String(items.length))];
  const body = items.length ? h('ul', { class: 'ov-rows' }, items.map(row)) : h('p', { class: 'muted' }, def.id === 'accepted' && earlier ? `No current accepted result. ${plural(earlier, 'mission')} had an earlier result accepted, which stays on record.` : def.empty);
  return details(key, SECTION_DEFAULT_OPEN[def.id], 'ov-section', summary, body);
}

// Rows the project overview lists: missions and ordinary workflow runs together, so every count and label
// that describes the overview uses this one set.
const projectRuns = (project) => (desk().workflow_runs || []).filter((r) => r.workspace_id === project.id);

// Open items come from the same rows the overview lists: everything not currently accepted, a result
// waiting for review included.
export const openItemCount = (project, missions) => overviewItems(missions, projectRuns(project)).items.filter((i) => i.section !== 'accepted').length;

// The header counts and the overview groups come from the same projection, so they cannot disagree.
export function inProgressCount(project, missions) {
  return overviewItems(missions, projectRuns(project)).items.filter((i) => i.section === 'active').length;
}

export function renderProjectOverview(box, project, missions) {
  const { items, cancelled, finished } = overviewItems(missions, (desk().workflow_runs || []).filter((r) => r.workspace_id === project.id));
  const needs = projectNeeds(project);
  const { groups } = needs;
  const by = (id) => items.filter((i) => i.section === id);
  // Items the shared status mapping says need the manager, minus those an Inbox card already covers.
  const carded = new Set(groups.flatMap((g) => g.cards.map((n) => String(n.task_id))));
  const waiting = items.filter((i) => i.task && itemKind(i) === 'needs' && !carded.has(String(i.id)));
  // A row's state can change with its conversation's state alone, so every conversation's state is part of the signature.
  const sig = sigOf(project.id, items, waiting.length, groups.map((g) => [g.id, g.cards.map((n) => [needKind(n), needTitle(n)])]), cancelled, finished, needs.unplaced, (desk().workflow_runs || []).map((r) => [r.id, r.status, r.updated_at]),
    (desk().sessions || []).map((s) => [s.id, s.state, s.waiting]));
  if (!setSig(box, sig)) return;
  // replaceChildren turns a null argument into the text "null", so drop the absent parts.
  box.replaceChildren(...[
    needsStrip(project, needs, waiting),
    h('div', { class: 'ov-sections' }, SECTIONS.map((s) => section(s, by(s.id), project, missions.filter((m) => m.acceptance?.reopened && !m.acceptance?.accepted).length))),
    finished.length ? h('p', { class: 'hint ov-finished' }, `${plural(finished.length, 'workflow run')} finished, with no review asked for: `,
      finished.slice(0, 5).map((r, i) => [i ? ', ' : '', h('a', { href: `#/workflow-run/${encodeURIComponent(r.id)}` }, r.title)]),
      finished.length > 5 ? ` and ${finished.length - 5} more` : '') : null,
    cancelled ? h('p', { class: 'hint ov-cancelled' }, `${plural(cancelled, 'cancelled mission')} not shown here. See the Missions tab.`) : null,
  ].filter(Boolean));
}
