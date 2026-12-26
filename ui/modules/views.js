import { $, $$, names as personal, caselessName, ApiError, DRIVER_LABEL, K, MOCK, applyAccent, PERM_LABEL, POLL_MS, TOOL_LABEL, act, activeProject, add, addonById, addonList, agentById, agentChip, agentList, api, assistantSessionId, auth, basename, busy, byName, cap, confirmBtn, count, desk, details, emptyEl, enc, expanded, firstLine, getDraft, h, icon, inline, isDefaultAgent, isSignedIn, isWindows, loadingEl, ls, md, missionAgents, mock, modelPicker, normPath, permLabel, plural, pollSoon, readRun, reconcile, render, route, runtimeById, runtimeCaps, runtimeList, runtimeModels, runtimeTiers, resolveModelSpec, safeDecode, safeUrl, sessionTitle, setDraft, setSig, sigOf, stateBadge, store, taskById, taskCode, technicalDetails, tierList, timeEl, toMs, toast, toolLabel, truncate, ui, wsName, wsPath } from './core.js';
import { allowedDirsField, directoryLines, loadGateWorkflowName, needKey, projectDirsEditor, stepKeys, workflowGateCard } from './inbox.js';
import { talkToAssistant } from './session.js';
import { statusPill } from './components.js';
import { COPY } from './copy.js';
import { renderNav, updateTitle } from './shell.js';
import { inProgressCount, openItemCount, renderProjectOverview, taskStatusKind } from './overview.js';
import { createProject, loadProjectIdentities, objectiveEl, objectiveOf, onProjectsChanged, openProject, projectEntry, projectHref, projectIdentities, renameControl } from './projects.js';
import { runtimeDestination } from './composer.js';
import { automationAction, callout, formValue, isQueued, knowledgeItem, missionRows, reviewedLead, reviewedRunLink, reviewedStage, boardStatus, WORK_COLS, modelText, newWorkBtn, openEditMission, openNewWork, openTask, paintTabs, projectRoutines, queueItem, renderAgentQueues, renderMailFeed, renderProjectConversations, staleConversationDirectory, renderRoutineList, renderSchedules, renderWatches, routineEditor, taskStatusLabel, taskView, toolText, wireTablist, workflows } from './work.js';
import { connectionCheckboxField, connectionSelectField, grantTrustForRevision, loadConnections, loadTrustGrant, openBindConnectionDialog, workspaceIdForPath, connectionSummary } from './connections.js';
import { attemptLabel, attemptOrder, attemptRecord, attemptsOf, canPreviewRef, flattenSteps, latestAttempt, localPreviewKey, receiptView, resetStepInspector, runNumber, runTelemetry, selectStep, selectedStep, inspectorVersion, statusLabel, stepInspector, stepsTable, workflowDag } from './workflows.js';


export const workflowStarts = new Map();
export const workflowRunPage = { id: null, run: null, loading: false, error: null, lastLoad: 0, seq: 0 };
let workflowEditorGeneration = 0;

function runName(run) {
  const workflow = (desk().workflows || []).find((w) => w.id === run.workflow_id);
  const label = h('span', null, workflow?.name || 'Workflow');
  if (!workflow) loadGateWorkflowName(label, run.workflow_id);
  return label;
}
const latestRevision = (run) => (desk().workflows || []).find((w) => w.id === run.workflow_id)?.revision ?? null;

export function workflowGraph(definition, run = null) {
  const branch = (steps) => h('ol', { class: 'workflow-branches' }, (steps || []).map((s) => {
    const attempts = attemptsOf(run, s.key);
    return h('li', { class: 'workflow-step', 'data-step-key': s.key },
      h('h3', null, s.key, ' ', h('span', { class: 'badge' }, s.kind)),
      h('p', { class: 'hint' }, 'Depends on: ', (s.depends_on || []).join(', ') || 'none'),
      s.kind === 'mission' ? h('p', null, s.title, ' · ', agentChip(s.agent, agentById(s.agent)?.name || s.agent)) : null,
      s.kind === 'task' ? h('p', null, s.title, ' · role ', h('strong', null, s.role || 'none')) : null,
      s.kind === 'gate' ? h('p', { class: 'pre' }, s.prompt) : null,
      attempts.map((a) => h('div', { class: `workflow-attempt status-${a.status}` },
        h('strong', null, `${attemptLabel(a)} · ${a.status}`),
        a.task_id != null ? [' · ', h('button', { type: 'button', class: 'linkish', onclick: () => openTask(a.task_id) }, a.mission_code || taskCode(a.task_id))] : null,
        h('p', { class: 'hint' }, `Attempt ${a.attempt}`, ' · ', timeEl(a.created_at)),
        h('details', { 'data-technical': '' },
          h('summary', null, 'Technical details'),
          h('p', { class: 'hint' }, `Attempt ID: ${a.id}`)),
        a.output_summary ? h('p', { class: 'pre' }, a.output_summary) : null,
        a.script_receipt || a.kind === 'script' ? h('details', null, h('summary', null, 'Script record'), receiptView(a)) : null,
        a.note ? h('p', { class: 'pre' }, a.note) : null)),
      s.kind === 'parallel' ? branch(s.steps) : null);
  }));
  return h('div', { class: 'workflow-graph', 'aria-label': 'Workflow steps and attempts' }, branch(definition?.steps));
}

export function renderWorkflowsPage() {
  const list = desk().workflows || [];
  reconcile($('#workflow-blueprints'), (desk().workflow_blueprints || []).map((b) => ({
    key: b.name, sig: sigOf(b), render: () => h('button', { type: 'button', class: 'btn',
      onclick: (e) => automationAction(e.currentTarget, 'workflow:copy-blueprint', () => api('POST', '/api/workflows', b)) },
    `Copy ${b.name}`),
  })));
  // A definition is shown as a graph with its own inspector; selection and fetched previews are part of the signature.
  const select = (w) => (key) => {
    selectStep(`def:${w.id}`, key);
    renderWorkflowsPage();
    $(`#workflows-list [data-workflow-id="${CSS.escape(w.id)}"] .dag-node[data-step-key="${CSS.escape(key)}"]`)?.focus();
  };
  reconcile($('#workflows-list'), list.length ? list.map((w) => ({
    key: w.id, sig: sigOf(w, workflowStarts.has(w.id), selectedStep(`def:${w.id}`), inspectorVersion(), (desk().workflow_runs || []).filter((r) => r.workflow_id === w.id).slice(0, 5)), render: () => {
      const view = { workflow_id: w.id, definition: w.definition, definition_revision: w.revision };
      const chosen = selectedStep(`def:${w.id}`);
      const focusKey = document.activeElement?.closest?.(`[data-workflow-id="${CSS.escape(w.id)}"] .dag-node`)?.dataset.stepKey;
      const card = h('article', { class: 'card panel', 'data-workflow-id': w.id },
        h('h2', null, w.name), h('p', { class: 'hint' }, `Revision ${w.revision}`),
        h('p', { class: 'pre' }, w.description),
        h('div', { class: 'run-workbench' }, workflowDag(w.definition, null, { selected: chosen, onSelect: select(w) }),
          stepInspector(view, chosen, () => renderWorkflowsPage())),
        h('div', { class: 'need-actions' },
          h('button', { type: 'button', class: 'btn btn-primary btn-sm', onclick: (e) => e.currentTarget.isConnected && workflowStartForm(w) }, 'Start run'),
          h('button', { type: 'button', class: 'btn btn-sm', onclick: (e) => e.currentTarget.isConnected && workflowEditor(w) }, 'Edit'),
          confirmBtn({ key: `workflow-archive:${w.id}:${w.revision}`, cls: 'btn btn-sm btn-danger', label: 'Archive', armedLabel: 'Confirm archive',
            run: (b) => automationAction(b, `workflow:${w.id}`, () => api('DELETE', `/api/workflows/${enc(w.id)}`, { revision: w.revision })) })),
        recentRuns(w),
        technicalDetails('Technical details', [h('p', { class: 'mono' }, `Workflow ${w.id}`)]));
      if (focusKey) queueMicrotask(() => $(`[data-workflow-id="${CSS.escape(w.id)}"] .dag-node[data-step-key="${CSS.escape(focusKey)}"]`)?.focus());
      return card;
    },
  })) : [{ key: 'empty', sig: 'empty', render: () => h('p', { class: 'empty' }, 'No workflows yet. Create one above.') }]);
}

// Only the runs the desk already holds are listed, each numbered by the server, so nothing here is counted in the browser.
function recentRuns(w) {
  const runs = (desk().workflow_runs || []).filter((r) => r.workflow_id === w.id).slice(0, 5);
  return h('section', { class: 'recent-runs', 'aria-label': 'Recent runs' }, h('h3', null, 'Recent runs'),
    runs.length ? h('ul', { class: 'stack' }, runs.map((r) => h('li', { 'data-run-id': r.id },
      h('a', { href: `#/workflow-run/${enc(r.id)}` }, Number.isInteger(r.run_number) ? `Run ${r.run_number}` : 'Run'), ' · ', statusLabel(r.status), ' · ', timeEl(r.created_at),
      technicalDetails('Technical details', [h('p', { class: 'mono' }, `Run ${r.id} · executed revision ${r.definition_revision}`)]))))
      : h('p', { class: 'muted' }, 'None of this workflow’s runs are among the latest runs across all workflows. Older runs may exist.'));
}

export function m4Dialog(id, title) {
  let dialog = $(`#${id}`);
  if (!dialog) { dialog = h('dialog', { id, 'aria-label': title }); document.body.appendChild(dialog); }
  if (dialog.open) { dialog.focus(); return null; }
  dialog.replaceChildren();
  dialog.showModal();
  return dialog;
}

// A completed run may transfer exactly one settled output. Reuse the
// regular start form so scripts, connection choices and retries stay visible.
function handoffForm(run) {
  if (run.status !== 'completed') return null;
  // Any settled step with a pinned artifact output may be handed off,
  // including script steps (no task_id); the API re-validates the pin.
  const outputs = [...new Map(run.steps.map((step) => [step.step_key, step])).values()]
    .filter((step) => step.status === 'done' && step.artifact_version
      && step.artifact_id?.startsWith('art_'));
  const targets = (desk().workflows || []).filter((w) => !w.archived);
  if (!outputs.length || !targets.length) return null;
  const source = h('select', { 'aria-label': 'Source step' },
    outputs.map((s) => h('option', { value: s.step_key }, s.step_key + ' · v' + s.artifact_version + ' · ' + s.artifact_id)));
  const target = h('select', { 'aria-label': 'Destination workflow' },
    h('option', { value: '' }, 'Choose a workflow'), targets.map((w) => h('option', { value: w.id }, w.name)));
  const next = h('button', { class: 'btn btn-sm', type: 'button', disabled: true, onclick: () => {
    const step = outputs.find((s) => s.step_key === source.value);
    const child = targets.find((w) => w.id === target.value);
    if (!child || !step) return;
    workflowStartForm(child, { workspace: run.workspace, handoff: { parent_run_id: run.id,
      step_key: step.step_key, artifact_id: step.artifact_id, version: step.artifact_version } });
  } }, 'Review handoff');
  target.addEventListener('change', () => { next.disabled = !target.value; });
  return h('details', { class: 'stack' }, h('summary', null, 'Hand off to another workflow'),
    h('div', { class: 'field-row' }, h('label', { class: 'field' }, h('span', null, 'Source step'), source),
      h('label', { class: 'field' }, h('span', null, 'Destination workflow'), target)), next);
}

// Show what the saved definition asks for; the server validates inputs and binds roles.
function workflowStartSummary(definition) {
  const steps = flattenSteps(definition?.steps);
  const roles = [...new Set(steps.flatMap((s) => [s.role, s.agent ? agentById(s.agent)?.name || s.agent : null,
    s.branch?.role, s.assignee, s.gate_policy?.evaluator?.role].filter(Boolean)))];
  const gates = steps.filter((s) => s.kind === 'gate' || s.gate_policy);
  const schema = definition?.input_schema;
  return h('div', { class: 'stack' },
    h('p', { class: 'hint' }, 'Required inputs: ', (schema?.required || []).join(', ') || 'None declared'),
    schema ? h('details', null, h('summary', null, 'Input schema'), h('pre', null, JSON.stringify(schema, null, 2))) : null,
    h('p', { class: 'hint' }, 'Participants: ', roles.join(', ') || 'None declared', roles.length ? ' (roles resolved at start)' : ''),
    h('p', { class: 'hint' }, 'Decisions: ', gates.map((s) => s.name || s.key).join(', ') || 'None declared'));
}

export function workflowStartForm(w, source = null) {
  const dialog = m4Dialog('workflow-start', 'Start workflow run');
  if (!dialog) return;
  const connection = auth.generation;
  const project = source?.project;
  const startKey = source?.handoff ? w.id + '/' + source.handoff.artifact_id
    : project ? JSON.stringify([w.id, project.id]) : w.id;
  const pendingStart = workflowStarts.get(startKey);
  const pending = pendingStart?.body;
  const handoff = pending?.handoff || source?.handoff;
  const workspace = h('input', { name: 'workspace', required: true, list: 'ws-options', value: pending?.workspace || project?.path || source?.workspace || ls.get(K.workspace, '') });
  const inputs = h('textarea', { name: 'inputs', rows: 4, value: JSON.stringify(pending?.inputs || {}, null, 2), required: true });
  // Only a confirmed script approval is bound to its displayed payload; an ordinary draft stays editable
  // while a retry still resubmits exactly the original request.
  workspace.readOnly = Boolean(project || handoff || pending?.script_trust);
  inputs.readOnly = Boolean(pending?.script_trust);
  const mission = h('select', { name: 'mission_id', disabled: !!pending });
  const listMissions = () => {
    const current = pending?.mission_id || mission.value;
    mission.replaceChildren(h('option', { value: '' }, 'No linked mission'),
      ...(project ? (projectPage.detail?.missions || []) : (desk().tasks || [])).filter((t) => !t.workflow_step_run_id && t.status !== 'cancelled'
        && (project ? wsPath(t.workspace) === project.path : normPath(wsPath(t.workspace)) === normPath(workspace.value.trim())))
        .map((t) => h('option', { value: t.id, selected: String(t.id) === String(current) }, t.code + ' · ' + t.title)));
  };
  listMissions();
  workspace.addEventListener('change', listMissions);
  const status = h('p', { class: 'hint', role: 'status' }, pending ? (pending.script_trust ? 'Pending request: retry recovers the original workspace and inputs.'
    : 'Pending request: retry resubmits the original request; later edits to this form are not sent.') : '');
  const scripts = (steps) => steps.flatMap((s) => s.kind === 'script' ? [s] : scripts(s.steps || []));
  const ghSteps = (steps) => steps.flatMap((s) => ((s.connection_kind === 'github' && (s.kind === 'task' || s.kind === 'mission')) ? [s] : []).concat(ghSteps(s.steps || [])));
  const review = pendingStart?.workflow || w;
  const operations = scripts(review.definition?.steps || []);
  const ghRoles = [...new Set(ghSteps(review.definition?.steps || []).map((s) => s.role || s.agent).filter(Boolean))];
  const start = h('button', { type: 'submit', class: 'btn btn-primary' }, operations.length ? 'Approve scripts and start' : 'Start');
  // Per-role GitHub connection pickers plus the live trust-grant state
  // for this revision. They follow the workspace field: changing it
  // rebuilds them for the new project.
  const ghBox = h('div', null);
  const trustLine = h('p', { class: 'hint', role: 'status' });
  let ghPickers = [];
  const paintGh = async () => {
    const wsId = workspaceIdForPath(workspace.value.trim());
    ghPickers = [];
    if (!ghRoles.length) { ghBox.replaceChildren(); trustLine.textContent = ''; return; }
    ghBox.replaceChildren(h('p', { class: 'hint' }, 'GitHub connections, one per role that touches GitHub:'));
    for (const role of ghRoles) {
      const field = connectionSelectField({ workspaceId: wsId, selected: pending?.bindings?.find((b) => b.role === role)?.connection_id || '', label: `GitHub connection · role ${role}`, required: true });
      ghPickers.push({ role, field });
      ghBox.appendChild(field.root);
    }
    if (wsId == null) {
      trustLine.textContent = 'Pick a known project folder to see its connections and trust grant.';
      return;
    }
    const grant = await loadTrustGrant(w.id, review.revision, wsId);
    if (!grant) trustLine.textContent = `No trust grant for revision ${review.revision} in this project. A run with scripts or GitHub steps will be rejected until you grant trust for this revision.`;
    else {
      const ids = (grant.connection_ids || []).map(connectionSummary).join(', ') || 'none';
      const actions = (grant.auto_send_kinds || []).join(', ') || 'none (every gate asks you)';
      const expiry = grant.expires_at ? `expires ${new Date(grant.expires_at).toLocaleString()}` : 'no expiry';
      trustLine.textContent = `Trust grant for revision ${review.revision}: approved connections ${ids}; scripts ${grant.script_trust ? 'approved' : 'not approved'}; permitted automatic actions: ${actions}; ${expiry}.`;
    }
  };
  workspace.addEventListener('change', () => void paintGh());
  const grantBtn = h('button', { type: 'button', class: 'btn btn-sm', hidden: true }, 'Grant trust for this revision');
  grantBtn.addEventListener('click', async () => {
    const wsId = workspaceIdForPath(workspace.value.trim());
    if (wsId == null) { status.textContent = 'Pick a known project folder first.'; return; }
    const ids = [...new Set(ghPickers.map((p) => p.field.value()).filter(Boolean))];
    const res = await act(grantBtn, () => grantTrustForRevision(w.id, review.revision, wsId, ids, operations.length > 0), 'Trust granted for this revision. Starting the run again.');
    if (!res) return;
    grantBtn.hidden = true;
    void paintGh();
    form.requestSubmit();
  });
  const form = h('form', { class: 'form-grid' }, h('h2', null, 'Start ', w.name),
    project ? h('p', null, 'Project: ', project.name || wsName(project.path), ' · Revision ', review.revision) : null,
    project ? workflowStartSummary(review.definition) : null,
    h('label', { class: 'field' }, h('span', null, 'Workspace'), workspace),
    handoff ? h('p', { class: 'hint' }, 'From run ' + handoff.parent_run_id + ' · ' + handoff.step_key + ' · ' + handoff.artifact_id + ' v' + handoff.version)
      : h('label', { class: 'field' }, h('span', null, 'Link evidence to mission'), mission),
    operations.length ? h('div', null, h('p', null, `Revision ${review.revision}: approve these exact local operations for this run. They run as your OS user; the workspace is not a sandbox.`),
      h('pre', null, JSON.stringify(operations, null, 2))) : null,
    ghBox, trustLine, grantBtn,
    h('label', { class: 'field' }, h('span', null, 'Inputs (JSON object)'), inputs), status,
    h('div', { class: 'form-actions' }, h('button', { type: 'button', class: 'btn', onclick: () => dialog.close() }, 'Close'), start));
  let revisionChanged = false;
  void paintGh();
  form.addEventListener('submit', (e) => {
    e.preventDefault();
    if (revisionChanged || connection !== auth.generation || !form.isConnected || !dialog.open) return;
    automationAction(start, `workflow-start:${connection}:${w.id}`, async () => {
      if (!workflowStarts.has(startKey)) {
        let value;
        try { value = JSON.parse(inputs.value); } catch { throw new ApiError(400, 'BAD_INPUTS', 'Inputs must be a JSON object.'); }
        if (!value || Array.isArray(value) || typeof value !== 'object') throw new ApiError(400, 'BAD_INPUTS', 'Inputs must be a JSON object.');
        const folder = project?.path || workspace.value.trim();
        const bindings = ghPickers.map((p) => ({ role: p.role, connection_id: p.field.value() })).filter((b) => b.connection_id);
        const body = { workspace: folder, inputs: value, request_id: crypto.randomUUID(),
          ...(project ? { revision: review.revision } : {}),
          ...(handoff ? { handoff } : mission.value ? { mission_id: Number(mission.value) } : {}),
          ...(operations.length ? { script_trust: { workspace: folder, revision: review.revision, definition: review.definition } } : {}),
          ...(bindings.length ? { bindings, connection_ids: [...new Set(bindings.map((b) => b.connection_id))] } : {}) };
        workflowStarts.set(startKey, { body, workflow: structuredClone(review) });
      }
      const body = workflowStarts.get(startKey).body;
      mission.disabled = true;
      if (body.script_trust) workspace.readOnly = inputs.readOnly = true;
      status.textContent = body.script_trust ? `Request ${body.request_id}: retries keep the approved workspace, inputs and scripts.`
        : `Request ${body.request_id}: a retry resubmits the original workspace and inputs, not later edits.`;
      const TRUST_CODES = ['SCRIPT_TRUST_REQUIRED', 'CONNECTION_NOT_GRANTED', 'CONNECTION_MISSING', 'CONNECTION_REVOKED'];
      try {
        const result = await api('POST', `/api/workflows/${enc(w.id)}/runs`, body);
        if (connection !== auth.generation) return;
        if (!result.run || typeof result.run.id !== 'string' || !result.run.id) throw new ApiError(0, 'unreachable', 'Missing run details. Retry the original request.');
        workflowStarts.delete(startKey);
        dialog.close();
        location.hash = `#/workflow-run/${enc(result.run.id)}`;
        return result;
      } catch (err) {
        if (connection === auth.generation && [400, 404, 409].includes(err.status) && !TRUST_CODES.includes(err.code)) { workflowStarts.delete(startKey); workspace.readOnly = Boolean(project || handoff); inputs.readOnly = mission.disabled = false; status.textContent = 'Request rejected. Review inputs before submitting again.'; }
        if (connection === auth.generation && err.code === 'REVISION_CHANGED' && project) {
          revisionChanged = true;
          status.textContent = 'The workflow changed. Close and reopen this form to review the latest definition.';
        }
        if (connection === auth.generation && TRUST_CODES.includes(err.code)) {
          // Keep the pending request: the operator grants trust for
          // this revision, then the same request retries unchanged.
          status.textContent = `${err.message} Grant trust for this revision, then start again — the workspace, inputs and connections stay as entered.`;
          grantBtn.hidden = false;
        }
        throw err;
      }
    });
  });
  dialog.appendChild(form);
}

export function retireWorkflowForms() {
  workflowEditorGeneration++;
  workflowStarts.clear();
  for (const dialog of $$('#workflow-start, #workflow-editor')) {
    dialog.close();
    dialog.replaceChildren();
    dialog.remove();
  }
  for (const list of $$('#workflows-list, #workflow-blueprints')) list.replaceChildren();
}

export function leaveWorkflowRun() {
  Object.assign(workflowRunPage, { id: null, run: null, loading: false, error: null, lastLoad: 0, seq: workflowRunPage.seq + 1 });
  $('#workflow-run-detail').replaceChildren();
  $('#view-workflow-run').classList.remove('is-reviewed');
  delete $('#workflow-run-detail').dataset.sig;
  resetStepInspector();
}

export async function loadWorkflowRun(id) {
  if (route.view !== 'workflow-run' || route.id !== id) return;
  const state = workflowRunPage;
  const project = activeProject();
  if (state.id !== null && state.project !== project) leaveWorkflowRun();
  state.id = id;
  state.project = project;
  if (state.loading || store.authFailed) return;
  const seq = state.seq;
  state.loading = true;
  try {
    const data = await readRun(id);
    if (seq !== state.seq) return;
    state.run = data.run;
    state.error = null;
  } catch (err) {
    if (seq === state.seq) state.error = err;
  } finally {
    if (seq === state.seq) {
      state.loading = false; state.lastLoad = Date.now();
      if (route.view === 'workflow-run' && route.id === id) { renderWorkflowRun(); updateTitle(); }
    }
  }
}

// Role bindings: role -> agent -> GitHub connection. A run blocked
// on its connection offers the rebind that resumes it.
export function runBindingsCard(r) {
  const bindings = r.bindings || [];
  if (!bindings.length) return null;
  void loadConnections(null);
  const needsGh = (role) => flattenSteps(r.definition?.steps || []).some((s) => (s.role || s.agent) === role && s.connection_kind === 'github');
  const blocked = r.status === 'blocked' && /CONNECTION_/.test(r.error || '');
  return h('article', { class: 'card panel' }, h('h2', null, 'Role bindings'),
    h('ul', { class: 'stack' }, bindings.map((b) => h('li', null,
      h('strong', null, b.role), ' → ', agentChip(b.agent_id, agentById(b.agent_id)?.name || b.agent_id),
      b.connection_id ? [' via ', h('span', null, connectionSummary(b.connection_id))] : needsGh(b.role) ? ' · no GitHub connection' : '',
      blocked && needsGh(b.role) ? [' ', h('button', { type: 'button', class: 'btn btn-sm', onclick: () => openBindConnectionDialog(r, b.role, () => loadWorkflowRun(r.id)) }, 'Bind a connection')] : null))),
    blocked ? h('p', { class: 'hint hint-warn' }, r.error) : null);
}

// Only the actual reviewed-mission shortcut owns this presentation. Ordinary
// workflow runs still use their own graph, steps, role bindings and history.
const isReviewedRun = (r) => !!r?.request_id?.startsWith('reviewed-mission:v1:');

function reviewedFailure(r, lead, review) {
  const raw = typeof r.error === 'string' ? r.error.trim() : '';
  const failedStep = lead?.status === 'failed' ? 'lead' : review?.status === 'failed' ? 'review' : null;
  if (!raw && !['failed', 'blocked', 'paused', 'cancelled'].includes(r.status) && !failedStep) return null;
  const step = raw.match(/^Step ([A-Za-z0-9_-]+) failed:\s*(.+)$/s);
  const stepKey = step?.[1] || failedStep;
  const reason = step ? step[2].trim() : raw;
  const who = stepKey === 'review' ? 'The independent review' : stepKey === 'lead' ? 'The lead' : 'The mission';
  const subject = stepKey === 'review' ? 'Independent review' : stepKey === 'lead' ? 'Lead' : 'Mission';
  const cancelled = stepKey === 'review' ? 'The independent review' : stepKey === 'lead' ? 'The lead’s mission' : 'The mission';
  const nativeExit = reason.match(/^T-\d+\s+native run\s+\S+\s+exited with code\s+([^;.\s]+)/i);
  const noReport = reason.match(/^T-\d+\s+exhausted recovery without a report/i);
  const wasCancelled = reason.match(/^T-\d+\s+was cancelled/i);
  const needsResolution = reason.match(/^T-\d+\s+needs operator resolution:\s*(.+)$/s);
  if (needsResolution) {
    return { label: 'Blocked', message: `This mission needs your resolution before it can continue: ${needsResolution[1].trim()}` };
  }
  if (/^Unbound role\(s\):/i.test(reason)) {
    return { label: 'Blocked', message: 'This mission is blocked because a required role could not be assigned.' };
  }
  if (wasCancelled) return { label: 'Cancelled', message: `${cancelled} was cancelled before reporting a result.` };
  if (noReport) return { label: `${subject} stopped`, message: `${who} stopped without reporting a result. Inspect its conversation for what went wrong.` };
  if (nativeExit) {
    return { label: `${subject} couldn’t finish`,
      message: `${who} couldn’t finish. ${COPY.stoppedEarly}. Inspect its conversation for what went wrong.` };
  }
  if (step) return { label: `${subject} failed`, message: `${who} couldn’t finish: ${reason}` };
  if (raw) {
    const label = ['blocked', 'paused'].includes(r.status) ? 'Blocked' : r.status === 'cancelled' ? 'Cancelled' : `${subject} failed`;
    return { label, message: raw };
  }
  if (['blocked', 'paused'].includes(r.status)) {
    return { label: 'Blocked', message: 'This mission is waiting for you before it can continue.' };
  }
  if (r.status === 'cancelled') return { label: 'Cancelled', message: 'This mission was cancelled before reporting a result.' };
  return { label: `${subject} failed`, message: 'This mission couldn’t finish. Open Technical details for the recorded error.' };
}

function reviewedMissionSummary(r, gate, gates, select) {
  const inputs = r.inputs || {};
  const bound = role => (r.bindings || []).find(b => b.role === role)?.agent_id || inputs[role];
  const lead = latestAttempt(r, 'lead'), review = latestAttempt(r, 'review'), decision = latestAttempt(r, 'decision');
  const refreshing = gate && decision?.decision_id !== gate.decision_id;
  const settled = !gate && r.status === 'completed' && decision?.status === 'done';
  const version = (gate || (settled ? decision : null))?.artifact_version;
  // While the desk and run are catching up to each other, show evidence from
  // the current decision only. A stale run's reports belong to activity, not to this outcome.
  const upstreamReport = (key) => gate?.upstream?.find((a) => a.step_key === key && a.status === 'done');
  const leadReport = lead?.status === 'done' ? lead : null;
  const acceptedReport = settled && decision.artifact_id
    ? attemptsOf(r, 'lead').find((a) => a.status === 'done' && a.artifact_id === decision.artifact_id && a.artifact_version === decision.artifact_version)
    : null;
  // The artifact pin can exist only on the decision, not on the task row.
  // A completed run's final lead report is still available in that case.
  const result = gate ? upstreamReport('lead') : acceptedReport || leadReport;
  const refs = Array.isArray(result?.refs) ? result.refs : [];
  const failure = reviewedFailure(r, lead, review);
  const findings = gate ? upstreamReport('review') : review?.status === 'done' && leadReport && attemptOrder(review, leadReport) > 0 ? review : null;
  const next = gate && !refreshing ? 'Your decision is needed.' : gate || decision?.status === 'gate'
    ? 'Waiting for the current decision to refresh.'
    : settled ? 'Result accepted.'
    : r.status === 'running' ? 'There’s no decision to make yet.' : 'No pending decision.';
  const stage = { lead: 0, review: 1, decision: 2 };
  const eventTime = (a) => toMs(a.completed_at || a.updated_at || a.created_at) || 0;
  const rows = (r.steps || []).filter(a => ['lead', 'review', 'decision'].includes(a.step_key))
    .filter(a => a.output_summary || a.note || a.artifact_id || a.task_id != null || a.kind === 'gate')
    .sort((a, b) => eventTime(b) - eventTime(a) || (b.generation || 1) - (a.generation || 1) ||
      stage[b.step_key] - stage[a.step_key] || attemptOrder(b, a));
  const event = a => {
    if (a.step_key === 'decision') return { gate: 'Decision requested', done: 'Result accepted', cancelled: 'Decision closed' }[a.status] || 'Decision updated';
    if (a.status === 'done') return a.step_key === 'lead' ? 'Lead reported a result' : 'Independent review completed';
    return `${a.step_key === 'lead' ? 'Lead work' : 'Independent review'} · ${statusLabel(a.status)}`;
  };
  const section = (title, ...nodes) => h('section', { class: 'reviewed-section' }, h('h2', null, title), nodes);
  const reportText = (text) => h('p', { class: 'reviewed-copy' }, text);
  const owner = (step) => taskById(step?.task_id)?.owner_session;
  const conversation = (step) => owner(step) ? `#/session/${enc(owner(step))}` : null;
  const person = (role, step) => {
    const a = agentById(bound(role));
    const launch = step?.telemetry?.native_launches?.findLast((l) => l.activation_recorded);
    // The profile can suggest a runtime before work starts, not describe accepted work.
    const tool = launch?.tool || (!settled && !launch ? a?.tool : null);
    const [machine, cli] = tool ? runtimeDestination(runtimeById(tool), tool) : [];
    const label = role === 'lead' ? 'Lead' : 'Reviewer';
    return h('div', { class: 'handoff-who' },
      h('span', { class: `handoff-icon handoff-${role === 'lead' ? 'lead' : 'review'}-icon` }, icon(role === 'lead' ? 'code' : 'checks')),
      h('div', null, conversation(step)
        ? h('a', { href: conversation(step), title: `Open ${label.toLowerCase()} conversation` }, a?.name || label)
        : a ? h('a', { href: `#/agents/${enc(a.id)}` }, a.name) : h('strong', null, label),
      cli ? h('p', null, `${cli} · ${machine}`) : settled ? null : h('p', null, label)));
  };
  const failedConversation = conversation(lead?.status === 'failed' ? lead : review?.status === 'failed' ? review : null);
  const status = gate ? 'Ready to review' : settled ? 'Accepted' : ({
    failed: 'Failed', blocked: 'Blocked', cancelled: 'Cancelled', paused: 'Paused', running: 'Working',
  }[r.status] || cap(statusLabel(r.status)));
  const statusClass = gate ? 'badge-needs' : settled ? 'badge-done'
    : r.status === 'failed' ? 'badge-danger' : r.status === 'running' ? 'badge-accent' : '';
  const team = h('aside', { class: 'reviewed-context', 'aria-label': 'Mission context' },
    h('section', { class: 'handoff-card' },
      h('h2', { class: 'eyebrow' }, 'Mission team'),
      person('lead', settled ? result : lead),
      h('p', { class: 'handoff-edge' }, 'Independent review'),
      person('reviewer', review)),
    r.workspace ? h('div', { class: 'handoff-card reviewed-project' },
      h('h2', { class: 'eyebrow' }, 'Project'), h('strong', null, icon('folder'), ' ', wsName(r.workspace))) : null,
    details(`reviewed-brief:${r.id}`, false, 'more', 'Mission brief', h('div', { class: 'more-body stack' },
      inputs.brief ? reportText(inputs.brief) : h('p', { class: 'hint' }, 'Brief unavailable.'),
      inputs.done_when ? h('p', { class: 'pre' }, h('strong', null, 'Done when: '), inputs.done_when) : null)));
  return h('article', { class: 'reviewed-mission-summary' },
    h('header', { class: 'reviewed-heading' },
      h('div', { class: 'reviewed-kicker' }, icon('checks'), 'Reviewed mission', h('span', { class: `badge ${statusClass}` }, status)),
      h('h1', null, inputs.title || 'Reviewed mission')),
    h('div', { class: 'desk-split' },
      h('div', { class: 'reviewed-primary' }, section('Outcome',
      result?.output_summary ? h('p', { class: 'reviewed-result-label' }, settled ? 'Accepted result' : gate ? 'Result for your review' : 'Latest lead report',
        version != null ? ` · version ${version}` : '') : null,
      result?.output_summary ? reportText(result.output_summary) : failure ? null : h('p', { class: 'hint' }, 'No lead result available yet.'),
      failure ? h('div', { class: 'reviewed-failure' }, h('strong', null, icon('alert'), failure.label),
        h('p', { class: 'reviewed-copy' }, failure.message),
        failedConversation ? h('a', { href: failedConversation, class: 'linkish' }, 'Open conversation', ' ', icon('arrowR', 'ico-sm')) : null) : null,
      findings?.output_summary ? h('div', { class: 'reviewed-findings' }, h('h3', null, 'Independent review'), reportText(findings.output_summary)) : null),
      section('Decision', h('p', { class: 'hint' }, next), gates.length ? h('div', { class: 'run-decisions' }, gates) : null),
      section('Deliverables', refs.length ? [
        h('ul', { class: 'reviewed-files' }, refs.map((ref) => h('li', null,
          h('span', { class: 'handoff-icon handoff-assistant-icon' }, icon(ref.kind === 'file' ? 'file' : 'ticket')),
          h('div', null, h('strong', null, ref.label || ref.kind),
            h('p', { class: 'hint' }, String(ref.value)))))),
        !refreshing ? h('button', { type: 'button', class: 'btn', onclick: () => select(result.step_key) },
          icon('file'), 'Inspect reported files', icon('chevR', 'ico-sm')) : null,
      ] : h('p', { class: 'hint' }, 'No deliverables reported.')),
      section('Activity', rows.length ? h('ol', { class: 'mission-events' }, rows.map(a => {
        const historical = latestAttempt(r, a.step_key)?.id !== a.id;
        const shown = !refreshing && !historical && (a.id === result?.id || a.id === findings?.id);
        const [iconName, tone] = { lead: ['code', 'lead'], review: ['checks', 'review'], decision: ['inbox', 'inbox'] }[a.step_key];
        return h('li', null,
          h('span', { class: `handoff-icon handoff-${tone}-icon` }, icon(iconName)),
          h('div', { class: 'grow' }, h('strong', null, event(a)),
            h('div', { class: 'hint' }, attemptLabel(a), historical ? ' · Previous' : refreshing ? ' · Last loaded' : '',
              ' ', timeEl(a.completed_at || a.updated_at || a.created_at)),
            a.step_key === 'decision' && a.note ? h('p', { class: 'pre' }, 'Feedback: ', a.note) : null,
            !shown && a.step_key !== 'decision' && (a.output_summary || a.note || a.refs?.length)
              ? details(`mission-activity:${r.id}:${a.id}`, false, 'mission-event-report', 'Recorded report and references',
                attemptRecord(r, refreshing ? { ...a, ref_preview: null } : a, true)) : null));
      })) : h('p', { class: 'hint' }, 'No work has been recorded yet.'))), team));
}

export function renderWorkflowRun() {
  if (route.view !== 'workflow-run') return;
  const state = workflowRunPage;
  const box = $('#workflow-run-detail');
  if (state.id !== route.id || state.project !== activeProject()) { loadWorkflowRun(route.id); box.replaceChildren(loadingEl()); return; }
  const r = state.run;
  const reviewed = isReviewedRun(r);
  const view = $('#view-workflow-run');
  if (view.classList.contains('is-reviewed') !== reviewed) {
    view.classList.toggle('is-reviewed', reviewed);
    renderNav();
  }
  $('#run-back').href = reviewed ? '#/missions' : '#/workflows';
  $('#run-back > span:last-child').textContent = reviewed ? 'Missions' : 'Workflows';
  const key = selectedStep(state.id);
  const pending = (desk().needs_you || []).filter((n) => n.kind === 'workflow_gate' && n.run_id === route.id);
  const currentDecision = pending.find(n => n.step_key === 'decision');
  const reviewStale = reviewed && currentDecision &&
    latestAttempt(r, 'decision')?.decision_id !== currentDecision.decision_id;
  // A run can arrive ahead of the desk poll that lists its destinations.
  const targets = r?.status === 'completed' ? (desk().workflows || []).map((w) => [w.id, w.name, w.revision, w.archived]) : [];
  const team = reviewed ? [r.inputs?.lead, r.inputs?.reviewer].map((id) => agentById(id)) : null;
  const owners = reviewed ? ['lead', 'review'].map((key) => taskById(latestAttempt(r, key)?.task_id)?.owner_session) : null;
  const sig = sigOf(r, targets, team, owners, state.error?.message, desk().needs_you, [...ui.done], [...ui.formOpen], inspectorVersion(), key);
  // Even a text selection or a focused gate form must not defer removal of a superseded local copy;
  // only the obsolete slots are detached then, and the rest of the detail catches up when the operator is done.
  const step = latestAttempt(r, key);
  const index = step?.ref_preview?.index;
  const ref = step?.refs?.[index];
  const current = !reviewStale && ref && canPreviewRef(ref, step, true, index) ? localPreviewKey(r.id, step, index, ref) : null;
  const staleSlots = [...box.querySelectorAll('[data-preview-key]')].filter((el) => el.dataset.previewKey !== current);
  if (busy(box)) {
    if (staleSlots.length) delete box.dataset.sig;
    staleSlots.forEach((el) => el.remove());
  } else if (setSig(box, sig)) {
    const focusKey = document.activeElement?.closest?.('.dag-node')?.dataset.stepKey;
    const gateFocus = document.activeElement?.closest?.('[data-gate-key]') ? [document.activeElement.closest('[data-gate-key]').dataset.gateKey, document.activeElement.textContent] : null;
    const scroll = $('.dag-scroll', box)?.scrollLeft || 0;
    const rerender = () => { if (route.view === 'workflow-run' && route.id === r?.id) { delete box.dataset.sig; renderWorkflowRun(); } };
    const select = (key) => {
      const fold = $('.reviewed-run-technical', box);
      if (fold) fold.open = true;
      selectStep(r.id, key);
      rerender();
      $(`.dag-node[data-step-key="${CSS.escape(key)}"]`, box)?.focus();
    };
    const steps = flattenSteps(r?.definition?.steps);
    const hasStep = (key) => steps.some((s) => s.key === key);
    if (r && key && !hasStep(key)) selectStep(r.id, null);
    const selected = r && selectedStep(r.id);
    const statuses = steps.map((s) => latestAttempt(r, s.key)?.status);
    const done = statuses.filter((status) => status === 'done').length;
    const skipped = statuses.filter((status) => status === 'skipped').length;
    // Keep the inbox decision and its drafts available while inspecting the evidence.
    const gates = pending.map((n) => workflowGateCard(n, needKey(n), r ? {
      hasStep: (key) => !reviewStale && hasStep(key), select, reviewed: reviewed && n === currentDecision, title: reviewed ? r.inputs?.title : null,
    } : null));
    const error = state.error ? h('p', { class: 'hint hint-warn', role: 'alert' }, state.error.message,
      r ? ' The run shown below is the last one loaded and may be out of date.' : null,
      h('button', { type: 'button', class: 'btn btn-sm', onclick: () => loadWorkflowRun(route.id) }, 'Try again')) : null;
    if (!r) {
      box.replaceChildren(error || loadingEl(), ...gates);
    } else {
      const pin = currentDecision || (r.status === 'completed' ? latestAttempt(r, 'decision') : null);
      const runDetails = [
        h('p', { class: 'mono' }, `Run ${r.id} · workflow ${r.workflow_id}`),
        h('p', null, `Executed revision ${r.definition_revision}`, latestRevision(r) != null ? ` (the latest is ${latestRevision(r)})` : ''),
        r.workspace ? h('p', { class: 'mono' }, r.workspace) : null,
        runTelemetry(r) ? h('p', null, 'Recorded telemetry: ', runTelemetry(r)) : null,
        reviewed && pin?.artifact_id ? h('p', { class: 'mono' }, 'Decision artifact ', pin.artifact_id, ' · version ', String(pin.artifact_version)) : null,
        reviewed && currentDecision?.decision_id ? h('p', { class: 'mono' }, `Decision ID ${currentDecision.decision_id}`) : null,
      ];
      const runHeader = h('article', { class: 'card panel' },
        h(reviewed ? 'h2' : 'h1', null, runName(r), runNumber(r) != null ? ` · Run ${runNumber(r)} ` : ' · Workflow run ', h('span', { class: 'badge' }, statusLabel(r.status))),
        h('p', null, steps.length ? `${done} of ${steps.length} steps done · ` : '',
          skipped ? `${skipped} skipped · ` : '', 'Started ', timeEl(r.created_at), r.workspace ? ` in ${wsName(r.workspace)}` : ''),
        r.mission_id ? h('button', { type: 'button', class: 'linkish', onclick: () => openTask(r.mission_id) }, 'Mission ' + taskCode(r.mission_id)) : null,
        r.parent_run_id ? h('p', null, h('a', { href: '#/workflow-run/' + enc(r.parent_run_id) }, 'Parent run'),
          r.handoff ? ' · ' + r.handoff.step_key + ' · ' + r.handoff.artifact_id + ' v' + r.handoff.version : ' · Workflow completion') : null,
        handoffForm(r),
        reviewed ? runDetails : technicalDetails('Technical details', runDetails),
        r.error ? h('p', { class: 'hint hint-warn' }, r.error) : null);
      const graph = workflowDag(r.definition, r, { selected, onSelect: select });
      const runSteps = h('article', { class: 'card panel' }, h('h2', null, 'Steps'), h('div', { class: 'table-scroll' }, stepsTable(r)),
        h('details', null, h('summary', null, 'Attempt history'), workflowGraph(r.definition, r)));
      let content;
      if (reviewed) {
        const fold = technicalDetails('Technical details', h('div', { class: 'stack reviewed-technical-body' },
          runHeader, runBindingsCard(r), graph,
          reviewStale ? h('p', { class: 'hint' }, 'Step details will refresh for the new decision.') : stepInspector(r, selected, rerender),
          runSteps), `reviewed-technical:${r.id}`);
        const previousFold = $('.reviewed-run-technical', box);
        if (previousFold?.dataset.run === r.id) fold.open = previousFold.open;
        fold.classList.add('card', 'panel', 'reviewed-run-technical');
        fold.dataset.run = r.id;
        content = [reviewedMissionSummary(r, currentDecision, gates, select), fold];
      } else {
        content = [runHeader, runBindingsCard(r), h('div', { class: 'run-workbench' },
          h('div', { class: 'stack' }, graph, gates.length && selected ? stepInspector(r, selected, rerender) : null),
          gates.length ? h('div', { class: 'stack run-decisions' }, gates) : stepInspector(r, selected, rerender)), runSteps];
      }
      box.replaceChildren(...[error, ...content].filter(Boolean));
    }
    const scroller = $('.dag-scroll', box);
    if (scroller) scroller.scrollLeft = scroll;
    if (focusKey) $(`.dag-node[data-step-key="${CSS.escape(focusKey)}"]`, box)?.focus();
    if (gateFocus) [...box.querySelectorAll(`[data-gate-key="${CSS.escape(gateFocus[0])}"] button`)].find((b) => b.textContent === gateFocus[1])?.focus();
  }
  if (!state.loading && Date.now() - state.lastLoad > POLL_MS) loadWorkflowRun(route.id);
}

export async function workflowEditor(workflow = null) {
  const dialog = m4Dialog('workflow-editor', 'Workflow editor');
  if (!dialog) return;
  const generation = ++workflowEditorGeneration;
  let w = workflow;
  if (w) {
    dialog.appendChild(loadingEl('Loading current definition...'));
    try { w = (await api('GET', `/api/workflows/${enc(w.id)}`)).workflow; }
    catch (err) {
      if (generation === workflowEditorGeneration && dialog.open) { dialog.close(); toast(err.message, 'error', err.code); }
      return;
    }
    if (!dialog.open || generation !== workflowEditorGeneration) return;
  }
  const field = (label, value = '', textarea = false) => h('label', { class: 'field' }, h('span', null, label),
    h(textarea ? 'textarea' : 'input', { value, rows: textarea ? 3 : null }));
  const name = field('Name', w?.name);
  const description = field('Description', w?.description, true);
  const maxAttempts = field('Maximum attempts (1–50)', String(w?.definition?.max_attempts ?? 10));
  const val = (node) => $('input, textarea, select', node).value;
  // Slice 3.4: failure policy is a common step field; retry limit is
  // not offered on gates or parallel joins (the server rejects it there).
  const failurePolicyField = (s) => h('label', { class: 'field' }, h('span', null, 'Failure policy'),
    h('select', null, ['fail_run', 'pause_for_operator', 'compensate_and_stop'].map((p) =>
      h('option', { value: p, selected: p === (s.failure_policy || 'fail_run') }, p.replace(/_/g, ' ')))));
  const retryField = (s) => field('Retry limit (0–10)', String(s.retry_limit ?? 0));
  const readFailurePolicy = (node) => { const v = val(node); return v && v !== 'fail_run' ? { failure_policy: v } : {}; };
  const readRetryLimit = (node) => {
    const n = Number(val(node));
    if (!Number.isInteger(n) || n < 0 || n > 10) throw new Error('Retry limit must be an integer from 0 to 10.');
    return n ? { retry_limit: n } : {};
  };
  // Step keys are global across the whole editor, nested steps included; every pick-list offers the keys as typed now.
  const keyInputs = new Set();
  const pickers = new Set();
  const liveKeys = () => [...new Set([...keyInputs].map((i) => i.value.trim()).filter(Boolean))];
  const repaintPickers = () => pickers.forEach((p) => p.paint());
  // Pick-list values are authored keys: ticking never rewrites them, and a reference no step matches stays listed
  // (marked) so it can be repaired rather than silently dropped.
  const keyPicker = (label, initial, own) => {
    const chosen = [...initial];
    const options = h('div', { class: 'key-options' });
    const root = h('div', { role: 'group', 'aria-label': label, class: 'field key-picker' }, h('span', null, label), options);
    const picker = {
      root,
      get value() { return [...chosen]; },
      rename(from, to) {
        const at = chosen.indexOf(from);
        if (at < 0) return;
        if (!chosen.includes(to)) chosen[at] = to;
      },
      paint() {
        const known = liveKeys();
        const mine = own?.value.trim();
        const group = label === 'Depends on' ? own.closest('[data-step-kind="parallel"]') : null;
        const children = group && group.querySelector('[data-key-input]') === own
          ? [...group.querySelectorAll('[data-key-input]')].filter(k => k !== own).map(k => k.value.trim()) : [];
        const listed = [...new Set([...known.filter((k) => k !== mine && !children.includes(k)), ...chosen])];
        options.replaceChildren(...(listed.length ? listed.map((k) => {
          const problem = !known.includes(k) ? 'no step has this key'
            : [...keyInputs].filter(i => i.value.trim() === k).length > 1 ? 'more than one step has this key'
            : children.includes(k) || k === mine ? 'not a valid dependency' : '';
          const box = h('input', { type: 'checkbox', checked: chosen.includes(k) });
          box.addEventListener('change', () => {
            const at = chosen.indexOf(k);
            if (box.checked && at < 0) chosen.push(k);
            else if (!box.checked && at >= 0) chosen.splice(at, 1);
          });
          return h('label', { class: `key-option${problem ? ' invalid' : ''}` }, box, h('span', null, problem ? `${k} (${problem})` : k));
        }) : [h('p', { class: 'hint key-none' }, 'No other steps yet.')]));
      },
    };
    pickers.add(picker);
    picker.paint();
    return picker;
  };
  const trackKey = (input) => {
    // The key the step's references currently use; it moves only when a rename is committed.
    let committed = input.value.trim();
    input.dataset.keyInput = '';
    keyInputs.add(input);
    input.addEventListener('input', repaintPickers);
    input.addEventListener('change', () => {
      const next = input.value.trim();
      const others = [...keyInputs].filter((i) => i !== input).map((i) => i.value.trim());
      // Only references to this step's own key move, once per committed edit, and never onto another step's key;
      // a collision leaves them untouched until the key is repaired.
      if (next && committed && next !== committed && !others.includes(next) && !others.includes(committed)) {
        pickers.forEach((p) => p.rename(committed, next));
        committed = next;
      } else if (next && !others.includes(next) && !committed) committed = next;
      repaintPickers();
    });
  };
  // Each route is its own label input and a pick-list of target steps; the label is sent exactly as typed.
  const routeFields = (s, own) => {
    const rows = [];
    const list = h('div', { class: 'stack' });
    const addRoute = (label = '', targets = []) => {
      const labelInput = h('input', { 'aria-label': 'Route label', value: label });
      const picker = keyPicker('Steps to run', targets, own);
      const entry = { labelInput, picker };
      const row = h('div', { class: 'stack route-row' }, labelInput, picker.root,
        h('button', { type: 'button', class: 'btn btn-xs', onclick: () => { rows.splice(rows.indexOf(entry), 1); pickers.delete(picker); row.remove(); } }, 'Remove route'));
      rows.push(entry);
      list.appendChild(row);
    };
    for (const [label, targets] of Object.entries(s.routes || {})) addRoute(label, targets);
    const routes = h('div', { role: 'group', 'aria-label': 'Routes', class: 'field' }, h('span', null, 'Routes (exact label, then the steps to run)'), list,
      h('button', { type: 'button', class: 'btn btn-xs', onclick: () => addRoute() }, 'Add route'));
    const fallback = keyPicker('Default route', s.default_route || [], own);
    return {
      nodes: [routes, fallback.root],
      read: () => {
        // A Map keeps labels such as __proto__ or constructor as ordinary data until they are serialized.
        const parsed = new Map();
        for (const { labelInput, picker } of rows) {
          const label = labelInput.value;
          if (/^\p{White_Space}*$/u.test(label)) throw new Error('Every route needs a label that is not blank.');
          if (parsed.has(label)) throw new Error(`Route label "${label}" appears more than once; merge its step keys onto one route.`);
          parsed.set(label, picker.value);
        }
        return { ...(parsed.size ? { routes: Object.fromEntries(parsed) } : {}), ...(fallback.value.length ? { default_route: fallback.value } : {}) };
      },
    };
  };
  const errors = h('p', { class: 'hint hint-warn', role: 'alert' });
  let serial = 1;
  const listEditor = (initial, inherited = []) => {
    const rows = [];
    const list = h('div', { class: 'stack' });
    const insert = (step) => {
      const s = step;
      const key = field('Key', s.key);
      const keyInput = $('input', key);
      trackKey(keyInput);
      const childKeys = new Set(s.kind === 'parallel' ? (s.steps || []).map((child) => child.key) : []);
      const entryDeps = (s.depends_on || []).filter((dep) => !childKeys.has(dep));
      // Persisted graphs include join and inherited edges; edit only local prerequisites.
      const deps = keyPicker('Depends on', entryDeps.filter((dep) => !inherited.includes(dep)), keyInput);
      const row = h('fieldset', { class: 'workflow-builder-step', 'data-step-kind': s.kind },
        h('legend', null, s.kind), key, deps.root);
      const entry = { row, read: null };
      const base = () => ({ key: keyInput.value.trim(), kind: s.kind, depends_on: deps.value });
      if (s.kind === 'parallel') {
        const children = listEditor(s.steps || [], entryDeps);
        row.appendChild(children.box);
        entry.read = () => ({ ...base(), steps: children.read() });
      } else if (s.kind === 'script') {
        const command = field('Command', s.command || '');
        const args = field('Arguments (JSON array of strings)', JSON.stringify(s.args || []), true);
        const timeout = field('Timeout seconds', String(s.timeout_seconds ?? 30));
        const cwd = field('Working subfolder', s.cwd_subdir || '');
        const policy = failurePolicyField(s);
        const retry = retryField(s);
        const routing = routeFields(s, keyInput);
        row.append(command, args, timeout, cwd, policy, retry, ...routing.nodes);
        entry.read = () => {
          const { cwd_subdir: _cwd, routes: _routes, default_route: _default, failure_policy: _fp, retry_limit: _rl, ...rest } = s;
          let argv;
          try { argv = JSON.parse(val(args)); } catch { throw new Error('Arguments must be a JSON array of strings.'); }
          if (!Array.isArray(argv) || !argv.every((a) => typeof a === 'string')) throw new Error('Arguments must be a JSON array of strings.');
          if (argv.some((a) => a.includes('\0'))) throw new Error('Arguments cannot contain NUL characters.');
          return { ...rest, ...base(), command: val(command), args: argv,
            timeout_seconds: Number(val(timeout)), ...(val(cwd).trim() ? { cwd_subdir: val(cwd).trim() } : {}), ...readFailurePolicy(policy), ...readRetryLimit(retry), ...routing.read() };
        };
      } else if (s.kind === 'gate') {
        const prompt = field('Prompt', s.prompt || '', true);
        const targets = keyPicker('Send back to', s.gate_policy?.route_back_to ?? s.send_back_targets ?? [], keyInput);
        const evaluator = h('label', { class: 'field' }, h('span', null, 'Gate evaluator'),
          h('select', null, ['operator', 'independent_reviewer', 'runtime'].map((e) =>
            h('option', { value: e, selected: e === (typeof s.gate_policy?.evaluator === 'string' ? s.gate_policy.evaluator : 'operator') }, e.replace(/_/g, ' ')))));
        const policy = failurePolicyField(s);
        row.append(prompt, targets.root, evaluator, policy);
        entry.read = () => {
          // A role-named evaluator ({role: ...}) has no select option
          // here; keep it rather than silently replacing it.
          const existing = s.gate_policy?.evaluator;
          // Preserve the artifact pin, conditions and verification rules that
          // have no corresponding form fields when editing another step.
          const { failure_policy: _fp, ...rest } = s;
          return { ...rest, ...base(), prompt: val(prompt), send_back_targets: targets.value,
            gate_policy: { ...s.gate_policy, evaluator: typeof existing === 'object' ? existing : val(evaluator), route_back_to: targets.value },
            ...readFailurePolicy(policy) };
        };
      } else if (s.kind === 'task') {
        const role = field('Role (agent name)', s.role || '');
        const title = field('Title', s.title || '');
        const brief = field('Brief', s.brief || '', true);
        const done = field('Done when', s.done_when || '');
        const permissions = h('select', { 'aria-label': 'Permissions' },
          ['', 'guarded', 'read-only', 'autopilot'].map((p) => h('option', { value: p, selected: p === (s.permissions || '') }, p || 'Agent default')));
        const isolation = h('input', { type: 'checkbox', checked: s.isolation === 'worktree' });
        const stance = field('Stance', s.stance || '', true);
        const addons = field('Extra add-ons (comma-separated ids)', (s.extra_addons || []).join(', '));
        // No agent is bound at edit time: the role resolves by name when
        // the run starts, so the model picker has no agent model to offer.
        const model = modelPicker({ value: s.model || '', agentModel: '', runtimeId: '' });
        const policy = failurePolicyField(s);
        const retry = retryField(s);
        const routing = routeFields(s, keyInput);
        row.append(role, title, brief, done,
          h('label', { class: 'field' }, h('span', null, 'Permissions'), permissions),
          h('label', { class: 'check' }, isolation, 'Own worktree'), stance, addons,
          h('div', { class: 'field' }, h('span', null, 'Model'), model), policy, retry, ...routing.nodes);
        entry.read = () => {
          if (model.incomplete) throw new Error(`Enter a model ID for step "${keyInput.value.trim()}", or choose another model.`);
          const { stance: _stance, extra_addons: _addons, model: _model, routes: _routes, default_route: _default, permissions: _permissions, isolation: _isolation, failure_policy: _fp, retry_limit: _rl, ...rest } = s;
          return { ...rest, ...base(), role: val(role).trim(), title: val(title), brief: val(brief), done_when: val(done),
            ...(permissions.value ? { permissions: permissions.value } : {}), ...(isolation.checked ? { isolation: 'worktree' } : {}),
            ...(val(stance).trim() ? { stance: val(stance).trim() } : {}), ...(stepKeys(val(addons)).length ? { extra_addons: stepKeys(val(addons)) } : {}),
            ...(model.value ? { model: model.value } : {}), ...readFailurePolicy(policy), ...readRetryLimit(retry), ...routing.read() };
        };
      } else {
        const agents = missionAgents();
        if (s.agent && !agents.some((a) => a.id === s.agent)) agents.push({ id: s.agent, name: `${s.agent} (unavailable)` });
        const agent = h('select', { 'aria-label': 'Agent' }, agents.map((a) => h('option', { value: a.id, selected: s.agent === a.id }, a.name)));
        const title = field('Title', s.title || '');
        const brief = field('Brief', s.brief || '', true);
        const done = field('Done when', s.done_when || '');
        const permissions = h('select', { 'aria-label': 'Permissions' },
          ['', 'guarded', 'read-only', 'autopilot'].map((p) => h('option', { value: p, selected: p === (s.permissions || '') }, p || 'Agent default')));
        const isolation = h('input', { type: 'checkbox', checked: s.isolation === 'worktree' });
        const stance = field('Stance', s.stance || '', true);
        const addons = field('Extra add-ons (comma-separated ids)', (s.extra_addons || []).join(', '));
        const model = modelPicker({ value: s.model || '', agentModel: agentById(agent.value)?.model || '', runtimeId: agentById(agent.value)?.tool || '' });
        agent.addEventListener('change', () => {
          const picked = agentById(agent.value);
          model.refresh({ agentModel: picked?.model || '', runtimeId: picked?.tool || '' });
        });
        const policy = failurePolicyField(s);
        const retry = retryField(s);
        const routing = routeFields(s, keyInput);
        row.append(h('label', { class: 'field' }, h('span', null, 'Agent'), agent), title, brief, done,
          h('label', { class: 'field' }, h('span', null, 'Permissions'), permissions),
          h('label', { class: 'check' }, isolation, 'Own worktree'), stance, addons,
          h('div', { class: 'field' }, h('span', null, 'Model'), model), policy, retry, ...routing.nodes);
        entry.read = () => {
          if (model.incomplete) throw new Error(`Enter a model ID for step "${keyInput.value.trim()}", or choose another model.`);
          const { stance: _stance, extra_addons: _addons, model: _model, routes: _routes, default_route: _default, permissions: _permissions, isolation: _isolation, failure_policy: _fp, retry_limit: _rl, ...rest } = s;
          return { ...rest, ...base(), agent: agent.value, title: val(title), brief: val(brief), done_when: val(done),
            ...(permissions.value ? { permissions: permissions.value } : {}), ...(isolation.checked ? { isolation: 'worktree' } : {}),
            ...(val(stance).trim() ? { stance: val(stance).trim() } : {}), ...(stepKeys(val(addons)).length ? { extra_addons: stepKeys(val(addons)) } : {}),
            ...(model.value ? { model: model.value } : {}), ...readFailurePolicy(policy), ...readRetryLimit(retry), ...routing.read() };
        };
      }
      row.appendChild(h('button', { type: 'button', class: 'btn btn-xs', onclick: () => {
        rows.splice(rows.indexOf(entry), 1);
        row.querySelectorAll('input[data-key-input]').forEach((i) => keyInputs.delete(i));
        for (const p of [...pickers]) if (row.contains(p.root)) pickers.delete(p);
        row.remove();
        repaintPickers();
      } }, 'Remove step'));
      rows.push(entry);
      list.appendChild(row);
      repaintPickers();
    };
    const controls = h('div', { class: 'need-actions' }, ['mission', 'task', 'script', 'parallel', 'gate'].map((kind) =>
      h('button', { type: 'button', class: 'btn btn-sm', onclick: () => insert(kind === 'script'
        ? { key: `script${serial++}`, kind, command: '', args: [], timeout_seconds: 30, depends_on: [] }
        : { key: `${kind}${serial++}`, kind, depends_on: [] }) }, `Add ${kind}`)));
    for (const step of initial) insert(step);
    return { box: h('div', { class: 'stack' }, list, controls), read: () => rows.map((r) => r.read()) };
  };
  const steps = listEditor(w?.definition?.steps || []);
  const save = h('button', { type: 'submit', class: 'btn btn-primary' }, 'Save workflow');
  const form = h('form', { class: 'form-grid' }, h('h2', null, w ? `Edit workflow · revision ${w.revision}` : 'New workflow'),
    name, description, maxAttempts, h('p', { class: 'hint' }, 'Keys and dependencies are global. Depends on and Send back to list the steps that exist; a reference to a missing step stays listed so you can fix it. Parallel child joins and inherited group prerequisites are automatic, not editable edges. Templates: {{inputs.name}}, {{steps.key.summary}}, {{steps.key.mission_code}}.'),
    steps.box, errors,
    h('div', { class: 'form-actions' }, h('button', { type: 'button', class: 'btn', onclick: () => dialog.close() }, 'Close'), save));
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    if (generation !== workflowEditorGeneration || !form.isConnected || !dialog.open) return;
    errors.textContent = '';
    let body;
    try {
      const limit = Number(val(maxAttempts));
      if (!Number.isInteger(limit) || limit < 1 || limit > 50) throw new Error('Maximum attempts must be an integer from 1 to 50.');
      const budget = limit === 10 && w?.definition?.max_attempts == null ? {} : { max_attempts: limit };
      const readSteps = steps.read();
      const hasTask = (list) => list.some((s) => s.kind === 'task' || (s.steps && hasTask(s.steps)));
      // Version 2 is required by any task step; a workflow already on
      // version 2 stays there. Version 1 gates carry no gate_policy.
      const version = hasTask(readSteps) || w?.definition?.version === 2 ? 2 : 1;
      const clean = (list) => list.map((s) => {
        const out = { ...s };
        if (version === 1) delete out.gate_policy;
        if (s.steps) out.steps = clean(s.steps);
        return out;
      });
      body = { name: val(name).trim(), description: val(description), definition: { ...(version === 2 ? { version: 2 } : {}),
        ...(w?.definition?.input_schema ? { input_schema: w.definition.input_schema } : {}), ...budget, steps: clean(readSteps) }, ...(w ? { revision: w.revision } : {}) };
    }
    catch (err) { errors.textContent = err.message; return; }
    const result = await act(save, () => api('POST', w ? `/api/workflows/${enc(w.id)}` : '/api/workflows', body), 'Workflow saved', (err) => {
      errors.textContent = `${err.code}: ${err.message}${err.code === 'REVISION_CHANGED' ? ' Close and reopen to review the latest revision. This draft was not replayed.' : ''}`;
    });
    if (result && generation === workflowEditorGeneration) dialog.close();
  });
  dialog.replaceChildren(form);
}

export function mockM4(method, path, body) {
  const d = mock.desk;
  const segments = path.split('/').slice(2).map(safeDecode);
  const [resource, id, action] = segments;
  const list = d[resource === 'workflow-runs' ? 'workflow_runs' : resource];
  if (method === 'GET') {
    if (!id) return structuredClone({ [resource === 'workflow-runs' ? 'workflow_runs' : resource]: list });
    const row = list.find((r) => r.id === id) || (resource === 'workflows' ? mock.archivedWorkflows.find((r) => r.id === id) : null);
    if (!row) throw new ApiError(404, 'NOT_FOUND', 'No mock resource');
    return structuredClone(resource === 'workflows' ? { workflow: row, runs: d.workflow_runs.filter((r) => r.workflow_id === id) } : { run: row });
  }
  if (resource === 'watches') {
    if (id === 'budget' && action === 'acknowledge') {
      const card = d.needs_you.find((n) => n.kind === 'watch_budget');
      if (!card || card.decision_id !== body.decision_id) throw new ApiError(409, 'WATCH_BUDGET_DECISION_CHANGED', 'Budget card changed'); // copy-lint: technical
      d.needs_you = d.needs_you.filter((n) => n !== card);
      return { ok: true };
    }
    d.watches = list.filter((w) => w.id !== id);
    return { deleted: true };
  }
  if (resource === 'approvals') {
    const approval = list.find((n) => n.id === id);
    if (!approval || approval.status !== 'pending' || approval.decision_id !== body.decision_id) throw new ApiError(409, 'APPROVAL_DECISION_CHANGED', 'Approval changed');
    approval.status = body.action === 'approve' ? 'approved' : 'denied';
    d.needs_you = d.needs_you.filter((n) => !(n.kind === 'approval' && (n.approval_id || n.id) === id));
    return structuredClone({ approval });
  }
  if (resource === 'workflow-runs') {
    const run = list.find((r) => r.id === id);
    const card = d.needs_you.find((n) => n.run_id === id && n.step_key === segments[3]);
    if (!run || !card || card.decision_id !== body.decision_id) throw new ApiError(409, 'GATE_DECISION_CHANGED', 'Gate changed');
    run.status = body.action === 'stop' ? 'cancelled' : 'running';
    d.needs_you = d.needs_you.filter((n) => n !== card);
    return structuredClone({ run });
  }
  if (action === 'runs') {
    const receipt = `workflow:${id}:${body.request_id}`;
    if (!mock.receipts.has(receipt)) {
      const workflow = list.find((w) => w.id === id);
      if (!workflow) throw new ApiError(404, 'NOT_FOUND', 'No mock workflow');
      const run = { id: crypto.randomUUID(), workflow_id: id, definition_revision: workflow.revision,
        definition: structuredClone(workflow.definition), workspace: body.workspace, inputs: body.inputs, status: 'running', steps: [], created_at: new Date().toISOString() };
      d.workflow_runs.unshift(run);
      mock.receipts.set(receipt, { run });
    }
    return structuredClone(mock.receipts.get(receipt));
  }
  let workflow = list.find((w) => w.id === id);
  if (!id) { workflow = { id: crypto.randomUUID(), revision: 1, ...body }; list.push(workflow); }
  else {
    if (!workflow || workflow.revision !== body.revision) throw new ApiError(409, 'REVISION_CHANGED', 'Mock workflow changed');
    if (method === 'DELETE') {
      workflow.archived = true;
      workflow.revision++;
      mock.archivedWorkflows.push(workflow);
      d.workflows = list.filter((w) => w !== workflow);
      return structuredClone({ archived: true, workflow });
    }
    else Object.assign(workflow, body, { revision: workflow.revision + 1 });
  }
  return structuredClone({ workflow });
}


// ---------- projects ----------

export const projectsPage = { items: null, loading: false, error: null, lastLoad: 0 };
export const projectPage = {
  id: null, detail: null, loading: false, error: null, lastLoad: 0, seq: 0, title: '', tab: 'missions',
  query: '', memory: null, memoryQuery: null, memoryError: null, memoryLoading: false, memorySeq: 0, memoryTimer: 0, memoryLast: 0,
  workflowRuns: null, workflowNext: null, workflowError: null, workflowLoading: false, workflowLast: 0,
};
export const projectDraftKey = (id, kind) => `project:${id}:${kind}`;
export const projectFormValues = (form) => Object.fromEntries(new FormData(form));

export async function loadProjects() {
  if (projectsPage.loading || store.authFailed) return;
  projectsPage.loading = true;
  try {
    // Folder and logical (folderless) projects alike; the identities say which logical ones have no workspace yet.
    const [data] = await Promise.all([api('GET', '/api/projects?managed=1'), loadProjectIdentities(true)]);
    projectsPage.items = data.projects || [];
    projectsPage.error = null;
  } catch (err) {
    projectsPage.error = err;
  } finally {
    projectsPage.loading = false;
    projectsPage.lastLoad = Date.now();
    if (route.view === 'projects') renderProjectsPage();
  }
}

const LOGICAL_ABOUT = 'Krino keeps this project’s files for you, so there is no folder to pick.';

// A logical project is named by the project, never by the private folder behind it; it can be renamed.
// The missions in a project's folder: the same set the project's counts and overview are built from.
const projectTasks = (project) => (desk().tasks || []).filter((t) => normPath(t.workspace) === normPath(project.path));

export function projectCard(project) {
  const name = project.name || basename(project.path) || 'Untitled project';
  const logical = !!project.managed;
  return h('article', { class: 'card project-card', 'data-project-card': String(project.id), 'data-project-kind': logical ? 'logical' : 'folder' },
    h('h2', null, h('a', { href: projectHref(project.id) }, icon('folder'), name)),
    logical ? h('p', { class: 'hint' }, LOGICAL_ABOUT) : null,
    logical ? objectiveEl({ ws: project.id }) : null,
    logical ? renameControl({ ws: project.id }, name, loadProjects) : null,
    project.about ? h('p', { class: 'project-about' }, truncate(firstLine(project.about), 240))
      : logical && objectiveOf({ ws: project.id }) ? null : h('p', { class: 'project-about' }, 'No description yet.'),
    h('div', { class: 'project-counts' }, h('span', null, plural(openItemCount(project, projectTasks(project)), 'open item')), h('span', null, `${inProgressCount(project, projectTasks(project))} working`)),
    // The folder is a technical detail: it stays one click away instead of leading the card.
    logical ? null : h('details', { class: 'project-tech' }, h('summary', null, 'Folder'), h('p', { class: 'project-folder mono' }, project.path)));
}

export function renderProjectsPage() {
  const box = $('#projects-list');
  if (projectsPage.items == null) {
    if (projectsPage.error) {
      if (setSig(box, sigOf('error', projectsPage.error.message))) {
        box.replaceChildren(emptyEl('alert', 'Couldn’t load projects.', projectsPage.error.message,
          h('button', { type: 'button', class: 'btn btn-sm', onclick: loadProjects }, 'Try again')));
      }
    } else if (setSig(box, 'loading')) box.replaceChildren(loadingEl('Loading projects…'));
  } else {
    const home = normPath(agentById(desk().assistant?.agent_id)?.project || '');
    const list = projectsPage.items.filter((p) => !home || normPath(p.path) !== home).slice().sort(byName);
    // A card shows its conversations' states and its workflow runs, so both are part of its signature: a change there must redraw it.
    const items = list.map((p) => ({ key: `p:${p.id}`, sig: sigOf(p, p.managed ? objectiveOf({ ws: p.id }) : '', projectTasks(p).map((t) => [t.status, t.acceptance?.accepted, t.owner_session]),
      (desk().sessions || []).map((s) => [s.id, s.state, s.waiting]), (desk().workflow_runs || []).filter((r) => r.workspace_id === p.id).map((r) => [r.id, r.status]), normPath(p.path)), render: () => projectCard(p) }));
    // A logical project made but not opened yet has no workspace row, so it is listed from its identity.
    for (const p of (projectIdentities() || []).map(projectEntry).filter((e) => e.logical && e.ws == null)) {
      items.push({ key: `i:${p.id}`, sig: sigOf(p.name, objectiveOf({ id: p.id })), render: () => h('article', { class: 'card project-card', 'data-project-card': p.id, 'data-project-kind': 'logical' },
        h('h2', null, h('button', { type: 'button', class: 'link-btn', onclick: () => openProject(p) }, icon('folder'), p.name)),
        h('p', { class: 'hint' }, LOGICAL_ABOUT), objectiveEl({ id: p.id }), renameControl({ id: p.id }, p.name, loadProjects)) });
    }
    if (projectsPage.error) items.unshift({ key: 'error', sig: projectsPage.error.message,
      render: () => h('p', { class: 'hint hint-warn', role: 'status' }, `Couldn’t refresh projects: ${projectsPage.error.message}`) });
    if (!items.some((i) => i.key !== 'error')) items.push({ key: 'empty', sig: 'empty', render: () => emptyEl('folder', 'No projects yet.', 'Create a project above, or give an agent work in a folder to start one.', newWorkBtn()) });
    reconcile(box, items);
  }
  if (!projectsPage.loading && Date.now() - projectsPage.lastLoad > 15000) loadProjects();
}

export function enterProject(id, tab) {
  if (tab) requestProjectTab(tab);
  if (projectPage.id === id) { applyRequestedTab(); return; }
  leaveProject();
  projectPage.id = id;
  projectPage.title = 'Project';
  applyRequestedTab();
  for (const selector of ['#project-head', '#project-overview', '#project-workflows', '#project-workflow-runs', '#project-conversation-directory', '#project-channel', '#project-messages', '#project-memory']) {
    const box = $(selector);
    box.replaceChildren();
    box.dataset.sig = '';
  }
  $('#project-spaces').hidden = true;
  $('#project-error').hidden = true;
  $('#project-memory-error').hidden = true;
  $('#project-head').appendChild(loadingEl('Loading project…'));
  for (const form of $$('[data-project-form]')) {
    form.reset();
    const draft = getDraft(projectDraftKey(id, form.dataset.projectForm)) || {};
    for (const [name, value] of Object.entries(draft)) {
      const field = form.elements.namedItem(name);
      if (field) field.value = value;
    }
    form.closest('details').open = Object.values(draft).some(Boolean);
  }
  $('#project-q').value = getDraft(projectDraftKey(id, 'query')) || '';
  projectPage.query = $('#project-q').value.trim();
  loadProject();
}

// Missions, Conversations and Settings are always shown; the rest sit under More.
export const PROJECT_TABS = ['missions', 'conversations', 'settings', 'channel', 'routines', 'memory', 'workflows'];
const PROJECT_MORE = ['channel', 'routines', 'memory', 'workflows'];
function setProjectMore(open) {
  const menu = $('#project-more-menu');
  if (open) {
    // Fixed to the viewport, so the scrolling tab row never clips the menu.
    menu.hidden = false;
    const r = $('#project-more-toggle').getBoundingClientRect();
    menu.style.top = `${r.bottom + 4}px`;
    menu.style.left = `${Math.max(8, Math.min(r.left, window.innerWidth - menu.offsetWidth - 8))}px`;
  }
  menu.hidden = !open;
  $('#project-more-toggle').setAttribute('aria-expanded', String(open));
}
let requestedProjectTab = null;

export function selectProjectTab(tab, focus) {
  if (!PROJECT_TABS.includes(tab)) tab = 'missions';
  if (tab !== 'conversations') staleConversationDirectory();
  projectPage.tab = tab;
  const more = PROJECT_MORE.includes(tab);
  // Focus stays on More when the choice came from inside its menu, which is about to close.
  const fromMenu = $('#project-more-menu').contains(document.activeElement);
  setProjectMore(false);
  paintTabs($('#project-tabs'), 'ppanel', PROJECT_TABS, tab, focus && !more);
  // Items inside More take part in the Tab order while the menu is open, so they carry no roving tabindex.
  for (const b of $$('#project-more-menu [role="tab"]')) b.removeAttribute('tabindex');
  $('#project-more-toggle').classList.toggle('on', more);
  if (more && (focus || fromMenu)) $('#project-more-toggle').focus();
  if (tab === 'conversations' && projectPage.detail) renderProjectConversations(projectPage.detail.project.path);
  if (tab === 'workflows' && projectPage.detail) renderProjectWorkflows(projectPage.detail.project);
}

// Lets Quick jump open a project directly on a tab; consumed by the next enterProject.
export function requestProjectTab(tab) { requestedProjectTab = tab; }

// Arrow keys cross only the visible tabs and the More button. Inside the open menu they move between its items,
// Escape closes it and returns focus to More, and Tab leaves it.
function wireProjectTabs() {
  const list = $('#project-tabs');
  const toggle = $('#project-more-toggle');
  const menu = $('#project-more-menu');
  const bar = [...$$('#project-tabs > [role="tab"]'), toggle];
  const items = () => [...menu.querySelectorAll('[role="tab"]')];
  const go = (tab, focus) => {
    selectProjectTab(tab, focus);
    if (projectPage.id) history.replaceState(null, '', `#/projects/${enc(projectPage.id)}${['conversations', 'workflows'].includes(tab) ? '/' + tab : ''}`);
  };
  list.addEventListener('click', (e) => {
    const b = e.target.closest('[role="tab"]');
    if (b) go(b.dataset.tab, false);
  });
  list.addEventListener('keydown', (e) => {
    if (menu.contains(e.target)) {
      const its = items();
      const i = its.indexOf(e.target);
      const step = { ArrowDown: 1, ArrowRight: 1, ArrowUp: -1, ArrowLeft: -1 }[e.key];
      if (step) its[(i + step + its.length) % its.length].focus();
      else if (e.key === 'Home') its[0].focus();
      else if (e.key === 'End') its[its.length - 1].focus();
      else if (e.key === 'Escape') { setProjectMore(false); toggle.focus(); }
      else return;
      e.preventDefault();
      return;
    }
    const i = bar.indexOf(e.target);
    if (i < 0) return;
    let j = null;
    if (e.key === 'ArrowDown' && e.target === toggle) { e.preventDefault(); setProjectMore(true); items()[0].focus(); return; }
    if (e.key === 'ArrowRight') j = (i + 1) % bar.length;
    else if (e.key === 'ArrowLeft') j = (i + bar.length - 1) % bar.length;
    else if (e.key === 'Home') j = 0;
    else if (e.key === 'End') j = bar.length - 1;
    if (j == null) return;
    e.preventDefault();
    if (bar[j] === toggle) toggle.focus();
    else go(bar[j].dataset.tab, true);
  });
}

function applyRequestedTab() {
  if (!requestedProjectTab) return;
  selectProjectTab(requestedProjectTab, false);
  requestedProjectTab = null;
}

export function leaveProject() {
  clearTimeout(projectPage.memoryTimer);
  projectPage.seq++;
  projectPage.memorySeq++;
  Object.assign(projectPage, {
    id: null, detail: null, loading: false, error: null, lastLoad: 0, title: '',
    query: '', memory: null, memoryQuery: null, memoryError: null, memoryLoading: false, memoryTimer: 0, memoryLast: 0,
    workflowRuns: null, workflowNext: null, workflowError: null, workflowLoading: false, workflowLast: 0,
  });
  selectProjectTab('missions', false);
}

export async function loadProject() {
  const { id, seq } = projectPage;
  if (!id || projectPage.loading || store.authFailed) return;
  projectPage.loading = true;
  try {
    const data = await api('GET', `/api/projects/${enc(id)}`);
    if (seq !== projectPage.seq) return;
    projectPage.detail = data;
    projectPage.error = null;
    for (const t of data.missions || []) ui.taskCache.set(String(t.id), t);
    if ((projectPage.query || projectPage.memoryQuery != null) && !projectPage.memoryLoading && Date.now() - projectPage.memoryLast > 15000) loadProjectMemory();
  } catch (err) {
    if (seq !== projectPage.seq) return;
    projectPage.error = err;
  } finally {
    if (seq === projectPage.seq) {
      projectPage.loading = false;
      projectPage.lastLoad = Date.now();
      renderProject();
    }
  }
}

export function renderProject() {
  if (!projectPage.id) return;
  const data = projectPage.detail;
  const head = $('#project-head');
  const error = $('#project-error');
  error.hidden = !projectPage.error || !data;
  error.textContent = projectPage.error && data ? `Couldn’t refresh this project: ${projectPage.error.message}` : '';
  if (!data) {
    if (projectPage.error && setSig(head, sigOf('error', projectPage.error.message))) {
      head.replaceChildren(emptyEl('alert', projectPage.error.status === 404 ? 'There’s no project here.' : 'Couldn’t load this project.',
        projectPage.error.message, h('button', { type: 'button', class: 'btn btn-sm', onclick: loadProject }, 'Try again')));
    }
  } else {
    const project = data.project;
    projectPage.title = project.name || basename(project.path) || 'Project';
    updateTitle();
    if (project.managed) loadProjectIdentities();
    const objective = project.managed ? objectiveOf({ ws: project.id }) : '';
    const openCount = openItemCount(project, data.missions);
    // Header: name, goal and New mission only. Counts sit on the Missions tab; folder and grants live under Settings.
    if (head.dataset.sig !== sigOf(project, objective) && !busy(head)) {
      head.dataset.sig = sigOf(project, objective);
      head.replaceChildren(h('div', { class: 'page-head project-head' },
        h('div', { class: 'grow' }, h('h1', null, projectPage.title),
          project.managed ? h('p', { class: 'hint' }, LOGICAL_ABOUT) : null,
          project.managed ? objectiveEl({ ws: project.id }) : null,
          project.managed ? renameControl({ ws: project.id }, projectPage.title, loadProject) : null,
          project.about ? md(project.about) : objective ? null : h('p', { class: 'page-sub muted' }, 'No description yet.')),
        h('button', { type: 'button', class: 'btn btn-primary', onclick: () => openNewWork(project.path) }, icon('plus'), 'New mission')));
    }
    const settings = $('#project-settings');
    if (settings.dataset.sig !== sigOf(project) && !busy(settings)) {
      settings.dataset.sig = sigOf(project);
      settings.replaceChildren(h('div', { class: 'project-settings-row' },
        project.managed ? null : h('div', { class: 'project-folder-row' }, h('span', { class: 'muted' }, 'Folder'), h('p', { class: 'project-folder mono' }, project.path)),
        projectDirsEditor(project)));
    }
    $('#ptab-missions-count').textContent = String(openCount);
    $('#project-spaces').hidden = false;
    if (projectPage.tab === 'conversations') renderProjectConversations(project.path);
    if (projectPage.tab === 'workflows') renderProjectWorkflows(project);
    renderRoutineList($('#project-routines'), projectRoutines(project));
    reconcile($('#project-queues'), (desk().standing_queues || []).filter((l) => l.project_id === project.id && l.paused).map((l) => ({
      key: `lane:${l.agent_id}`, sig: sigOf(l), render: () => queueItem(l), // copy-lint: technical
    })));
    renderProjectOverview($('#project-overview'), project, data.missions || []);
    renderMailFeed($('#project-channel'), data.channel || [], 'No channel posts yet. Share a note above.');
    renderMailFeed($('#project-messages'), data.messages || [], 'No direct messages yet.', true);
    renderProjectMemory();
  }
  if (!projectPage.loading && Date.now() - projectPage.lastLoad > 5000) loadProject();
}

// Use the existing project-filtered run directory, not the globally bounded desk history.
// The first page refreshes everything already listed; "Show more" appends the next page.
async function loadProjectWorkflowRuns(more = false) {
  const { id, seq, detail } = projectPage;
  if (!detail || projectPage.workflowLoading || store.authFailed) return;
  if (more && projectPage.workflowNext == null) return;
  projectPage.workflowLoading = true;
  const loaded = projectPage.workflowRuns?.length || 0;
  const path = more
    ? `/api/workflow-runs?project_id=${enc(id)}&offset=${projectPage.workflowNext}`
    : `/api/workflow-runs?project_id=${enc(id)}&limit=${Math.min(500, Math.max(100, loaded))}`;
  try {
    const data = await api('GET', path);
    if (seq !== projectPage.seq) return;
    const page = (data.workflow_runs || []).filter((r) => String(r.workspace_id) === String(id));
    // A run started between pages shifts the offsets, so appended pages can repeat a run already listed.
    const listed = more ? projectPage.workflowRuns || [] : [];
    const seen = new Set(listed.map((r) => r.id));
    projectPage.workflowRuns = more ? [...listed, ...page.filter((r) => !seen.has(r.id))] : page;
    projectPage.workflowNext = data.next_offset ?? null;
    projectPage.workflowError = null;
  } catch (err) {
    if (seq === projectPage.seq) projectPage.workflowError = err;
  } finally {
    if (seq === projectPage.seq) {
      projectPage.workflowLoading = false;
      projectPage.workflowLast = Date.now();
      if (projectPage.tab === 'workflows') renderProjectWorkflows(detail.project);
    }
  }
}

function renderProjectWorkflows(project) {
  const list = (desk().workflows || []).filter((w) => !w.archived);
  reconcile($('#project-workflows'), list.length ? list.map((w) => ({
    key: w.id, sig: sigOf(w), render: () => h('div', { class: 'project-card stack' },
      h('h3', null, w.name, ' · Revision ', w.revision), w.description ? h('p', null, w.description) : null,
      h('div', { class: 'need-actions' },
        h('button', { type: 'button', class: 'btn btn-sm btn-primary', onclick: () => workflowStartForm(w, { project }) }, 'Start run'),
        h('button', { type: 'button', class: 'btn btn-sm', onclick: () => workflowEditor(w) }, 'Edit workflow'))),
  })) : [{ key: 'empty', sig: 'empty', render: () => h('p', { class: 'muted' }, 'No saved workflows. ', h('a', { href: '#/workflows' }, 'Open workflows')) }]);
  const runs = projectPage.workflowRuns;
  const items = (runs || []).map((r) => ({
    key: r.id, sig: sigOf(r.id, r.workflow_id, r.definition_revision, r.run_number, r.status, r.created_at),
    render: () => h('p', null, runName(r), ' · ',
      h('a', { href: `#/workflow-run/${enc(r.id)}` }, runNumber(r) != null ? `Run ${runNumber(r)}` : 'Run'),
      ' · ', statusLabel(r.status), ' · Revision ', r.definition_revision, ' · ', timeEl(r.created_at)),
  }));
  if (runs && projectPage.workflowNext != null) items.push({ key: 'more', sig: sigOf('more', projectPage.workflowNext),
    render: () => h('p', null, h('button', { type: 'button', class: 'btn btn-sm', onclick: () => loadProjectWorkflowRuns(true) }, 'Show more')) });
  if (projectPage.workflowError) items.unshift({ key: 'error', sig: projectPage.workflowError.message,
    render: () => h('p', { role: 'alert' }, projectPage.workflowError.message, ' ',
      h('button', { type: 'button', class: 'btn btn-sm', onclick: () => loadProjectWorkflowRuns() }, 'Try again')) });
  else if (!runs) items.push({ key: 'loading', sig: 'loading', render: () => loadingEl('Loading runs…') });
  else if (!runs.length) items.push({ key: 'empty', sig: 'empty', render: () => h('p', { class: 'muted' }, 'No runs in this project yet.') });
  reconcile($('#project-workflow-runs'), items);
  if (!projectPage.workflowLoading && Date.now() - projectPage.workflowLast > 5000) loadProjectWorkflowRuns();
}

export async function loadProjectMemory() {
  const { id, detail } = projectPage;
  if (!id || !detail || store.authFailed) return;
  const query = $('#project-q').value.trim();
  const seq = ++projectPage.memorySeq;
  projectPage.memoryLoading = true;
  projectPage.memoryError = null;
  renderProjectMemory();
  try {
    const data = await api('GET', `/api/knowledge?q=${enc(query)}&workspace=${enc(detail.project.path)}`);
    if (seq !== projectPage.memorySeq) return;
    projectPage.memory = data.items || [];
    projectPage.memoryQuery = query;
  } catch (err) {
    if (seq !== projectPage.memorySeq) return;
    projectPage.memoryError = err;
  } finally {
    if (seq === projectPage.memorySeq) {
      projectPage.memoryLoading = false;
      projectPage.memoryLast = Date.now();
      renderProjectMemory();
    }
  }
}

export function renderProjectMemory() {
  const box = $('#project-memory');
  const query = projectPage.query;
  const error = $('#project-memory-error');
  error.hidden = !projectPage.memoryError;
  error.textContent = projectPage.memoryError ? `Couldn’t search this project’s memory: ${projectPage.memoryError.message}` : '';
  if (projectPage.memoryError) {
    reconcile(box, [{ key: 'error', sig: projectPage.memoryError.message, render: () => h('button', {
      type: 'button', class: 'btn btn-sm', onclick: loadProjectMemory,
    }, 'Try search again') }]);
    return;
  }
  if (query && projectPage.memoryQuery !== query) {
    reconcile(box, [{ key: 'loading', sig: 'loading', render: () => loadingEl('Searching memory…') }]);
    return;
  }
  const found = projectPage.memoryQuery === query && projectPage.memory != null ? projectPage.memory : projectPage.detail?.memory || [];
  const items = found.map((k) => ({ key: `k:${k.id}`, sig: sigOf(k), render: () => knowledgeItem(k) }));
  if (!items.length) items.push({ key: 'empty', sig: query, render: () => h('p', { class: 'empty empty-sm' },
    query ? `Nothing in this project’s memory matches “${query}”.` : 'No memory for this project yet. Add a reusable finding above.') });
  reconcile(box, items);
}

export function setupProjects() {
  onProjectsChanged(() => { if (route.view === 'projects') renderProjectsPage(); else if (route.view === 'project') renderProject(); });
  $('#project-new').addEventListener('submit', async (e) => {
    e.preventDefault();
    const form = e.currentTarget;
    const input = form.elements.namedItem('name');
    const name = input.value.trim();
    if (!name) return;
    const objective = form.elements.namedItem('objective').value.trim();
    const made = await act(form.querySelector('button[type=submit]'), () => createProject(name, objective), 'Project created');
    if (!made?.ws) return;
    input.value = '';
    form.elements.namedItem('objective').value = '';
    loadProjects();
    await openProject(made);
  });
  wireProjectTabs();
  selectProjectTab('missions', false);
  $('#project-more-toggle').addEventListener('click', (e) => { e.stopPropagation(); setProjectMore($('#project-more-menu').hidden); });
  document.addEventListener('click', (e) => { if (!e.target.closest('#project-more')) setProjectMore(false); });
  document.addEventListener('keydown', (e) => { if (e.key === 'Escape') setProjectMore(false); });
  $('#project-more').addEventListener('focusout', (e) => { if (!e.currentTarget.contains(e.relatedTarget)) setProjectMore(false); });
  $('#project-conversation-add').addEventListener('click', () => {
    if (projectPage.detail) openNewWork(projectPage.detail.project.path, true);
  });
  $('#project-routine-add').addEventListener('click', () => { if (projectPage.detail) routineEditor(null, projectPage.detail.project.path); });
  const search = $('#project-q');
  const searchNow = () => { clearTimeout(projectPage.memoryTimer); loadProjectMemory(); };
  search.addEventListener('input', () => {
    projectPage.query = search.value.trim();
    projectPage.memorySeq++;
    projectPage.memoryLoading = false;
    projectPage.memory = null;
    projectPage.memoryQuery = null;
    projectPage.memoryError = null;
    setDraft(projectDraftKey(projectPage.id, 'query'), search.value);
    clearTimeout(projectPage.memoryTimer);
    projectPage.memoryTimer = setTimeout(loadProjectMemory, 250);
    renderProjectMemory();
  });
  $('#project-search').addEventListener('submit', (e) => { e.preventDefault(); searchNow(); });
  for (const form of $$('[data-project-form]')) {
    const kind = form.dataset.projectForm;
    form.addEventListener('input', () => {
      if (!projectPage.id) return;
      const values = projectFormValues(form);
      setDraft(projectDraftKey(projectPage.id, kind), Object.values(values).some(Boolean) ? values : null);
    });
    form.addEventListener('submit', async (e) => {
      e.preventDefault();
      const { id, detail } = projectPage;
      if (!id || !detail || !form.reportValidity()) return;
      const values = projectFormValues(form);
      const payload = { workspace: detail.project.path };
      for (const [name, raw] of Object.entries(values)) if (String(raw).trim()) payload[name] = String(raw).trim();
      const memory = kind === 'memory';
      if (memory ? !payload.title || !payload.body : !payload.subject || !payload.body || (kind === 'direct' && !payload.to)) {
        toast(memory ? 'Add a title and a body.' : 'Add a subject, message and recipient when sending directly.', 'error');
        return;
      }
      const key = projectDraftKey(id, kind);
      setDraft(key, values);
      const res = await act(form.querySelector('[type="submit"]'),
        () => api('POST', memory ? '/api/knowledge' : '/api/mail', payload),
        memory ? 'Added to this project’s memory' : kind === 'channel' ? 'Posted to the project channel' : 'Direct message sent');
      if (!res) return;
      if (sigOf(getDraft(key)) === sigOf(values)) setDraft(key, null);
      if (projectPage.id === id) {
        if (sigOf(projectFormValues(form)) === sigOf(values)) { form.reset(); form.closest('details').open = false; }
        loadProject();
        if (memory) loadProjectMemory();
      }
    });
  }
}


// ---------- settings (#/settings/<tab>) ----------

export const SETTINGS_TABS = ['personalization', 'models', 'clis', 'defaults', 'advanced'];
const ACCENT_SWATCHES = [['#5b5bd6', 'Indigo'], ['#7c3aed', 'Violet'], ['#2563eb', 'Blue'], ['#0ea5e9', 'Sky'], ['#0f9d8a', 'Teal'],
  ['#16a34a', 'Green'], ['#d97706', 'Amber'], ['#ef5b2f', 'Orange'], ['#e11d48', 'Rose']];
const NAME_ERROR = 'Names must be 1–40 characters on one line';
const trimPersonalName = (value) => String(value ?? '').replace(/^[\s\uFEFF]+|[\s\uFEFF]+$/gu, '');
// `extra` holds what only GET /api/settings returns; leaving the page or the connection drops it with the seq fence.
export const st = { tab: null, seq: 0, extra: {}, version: '', focus: false };

const settingsForm = (tab) => $(`#form-${tab}`);
const settingsHash = (tab) => (tab === 'personalization' ? '#/settings' : `#/settings/${tab}`);
const optValue = (f, n) => f.elements.namedItem(n).value.trim() || null;

// Names count Unicode scalars, like the server, and may not hold lone surrogates, controls or line breaks.
export function nameProblem(raw, allowBlank = false) {
  if (/\p{Cs}|\p{Cc}|[\u2028\u2029]/u.test(raw)) return true;
  const n = [...trimPersonalName(raw)].length;
  return n > 40 || (!allowBlank && n < 1);
}

function renderTold() {
  const f = settingsForm('personalization');
  const text = (n, fallback) => JSON.stringify(f.elements.namedItem(n).value.trim() || fallback);
  const operator = text('operator', 'the operator');
  $('[data-agents-told]').textContent = `You are an agent working for ${operator}. ${text('product_name', 'Krino')}, the command center for ${operator}, gives you missions: each has an outcome and a "done when". Their assistant is called ${text('assistant_name', 'Assistant')}.`;
}

// A form being edited, or holding focus, keeps what you typed; the rest follows the server.
function fillClean(tab, fill) {
  const f = settingsForm(tab);
  if (f.dataset.dirty === '1' || f.contains(document.activeElement)) return;
  fill(f, (n) => f.elements.namedItem(n));
}

export function fillSettings(s) {
  fillClean('personalization', (f, el) => {
    const pick = (v, d) => (typeof v === 'string' && v.trim() ? v.trim() : d);
    f.base = {
      product_name: pick(s.product_name, 'Krino'), home_name: pick(s.home_name, 'Home'), assistant_name: pick(s.assistant_name, 'Assistant'),
      operator: typeof s.operator === 'string' ? s.operator : '',
      accent: ACCENT_SWATCHES.some(([hex]) => hex === s.accent) ? s.accent : '#5b5bd6',
    };
    for (const n of ['product_name', 'home_name', 'assistant_name', 'operator']) el(n).value = f.base[n];
    for (const r of $$('input[name="accent"]', f)) r.checked = r.value === f.base.accent;
    renderTold();
  });
  fillClean('models', () => {
    renderModelsPanel();
  });
  fillClean('clis', (f, el) => {
    el('generic_executable').value = s.generic_harness?.executable || '';
    el('generic_model').value = s.generic_harness?.model || '';
    el('generic_auth').checked = Boolean(s.generic_harness?.secret_env);
  });
  fillClean('defaults', (f, el) => {
    el('max_agents').value = s.max_agents ?? '';
    const agentSel = el('default_agent');
    const agents = missionAgents().slice().sort(byName);
    const cur = s.default_agent || '';
    const opts = agents.map((a) => h('option', { value: a.id }, a.name));
    const stale = !!cur && !agents.some((a) => a.id === cur);
    const fb = missionAgents()[0];
    const fallback = fb ? `new jobs use ${fb.name}, the first agent, until you choose` : 'no agent is available';
    if (stale) opts.unshift(h('option', { value: cur }, agentById(cur) ? `${agentById(cur).name} (archived; ${fallback})` : `${cur} (unavailable; ${fallback})`));
    if (stale) agentSel.dataset.stale = cur; else delete agentSel.dataset.stale;
    if (!opts.length) opts.push(h('option', { value: '' }, 'No agents yet'));
    agentSel.replaceChildren(...opts);
    agentSel.value = cur || agents[0]?.id || '';
    agentSel.disabled = !agents.length && !cur;
    const toolSel = el('default_tool');
    const rts = Array.isArray(s.runtimes) && s.runtimes.length ? s.runtimes : runtimeList();
    const curTool = s.default_tool || 'copilot';
    const toolOpts = rts.map((r) => h('option', { value: r.id }, r.name));
    if (curTool && !rts.some((r) => r.id === curTool)) toolOpts.unshift(h('option', { value: curTool }, toolLabel(curTool)));
    toolSel.replaceChildren(...toolOpts);
    toolSel.value = curTool;
    el('default_model').value = s.default_model || '';
    el('default_permissions').value = s.default_permissions || 'guarded';
  });
  fillClean('advanced', (f, el) => {
    el('automatic_check_ins').defaultChecked = el('automatic_check_ins').checked = s.automatic_check_ins !== false;
    const deny = Array.isArray(s.extra_deny) ? s.extra_deny : String(s.extra_deny || '').split(/\r?\n/);
    el('extra_deny').value = deny.map((x) => String(x).trim()).filter(Boolean).join('\n');
  });
  $('#settings-port').textContent = `Serving on ${location.host}.`;
}

const TIER_NAMES = ['fast', 'workhorse', 'frontier'];

// Each tab saves only its own fields, and the personalization tab only the names it changed, so an
// untouched historical value is never revalidated and no save resets another tab's settings.
const SETTINGS_BODY = {
  personalization(f) {
    const error = $('#personalization-error');
    error.textContent = '';
    const fail = (message, name) => { error.textContent = message; f.elements.namedItem(name).focus(); return null; };
    const body = {};
    for (const [name, blankOk] of [['product_name', false], ['home_name', false], ['assistant_name', false], ['operator', true]]) {
      const raw = f.elements.namedItem(name).value;
      if (raw === f.base?.[name]) continue;
      if (nameProblem(raw, blankOk)) {
        const label = f.elements.namedItem(name).closest('label')?.querySelector('span')?.textContent;
        return fail(label && /\p{Cc}|[\u2028\u2029]/u.test(raw) ? `${label} can't contain control characters or line breaks. ${NAME_ERROR}.` : NAME_ERROR, name);
      }
      body[name] = trimPersonalName(raw);
    }
    const same = (a, b) => caselessName(a) === caselessName(b);
    if (body.assistant_name !== undefined && !same(body.assistant_name, f.base?.assistant_name)) {
      const clash = agentList().find((a) => !a.builtin && caselessName(a.name) === caselessName(body.assistant_name));
      if (clash) return fail(`The assistant can't share a name with agent ${clash.name}`, 'assistant_name');
    }
    const accent = f.querySelector('input[name="accent"]:checked')?.value;
    if (accent && accent !== f.base?.accent) body.accent = accent;
    return body;
  },
  models: () => ({}),
  clis(f) {
    const el = (n) => f.elements.namedItem(n);
    return {
      generic_harness: optValue(f, 'generic_executable') ? {
        protocol: 'claude-print-v1', executable: optValue(f, 'generic_executable'), model: optValue(f, 'generic_model'),
        secret_env: el('generic_auth').checked ? 'KRINO_CLAUDE_API_KEY' : null,
      } : null,
    };
  },
  defaults(f) {
    const el = (n) => f.elements.namedItem(n);
    const max = Math.round(Number(el('max_agents').value));
    if (!Number.isFinite(max) || max < 1 || max > 16) { el('max_agents').focus(); toast('Max agents must be between 1 and 16.', 'error'); return null; }
    const body = {
      max_agents: max,
      default_tool: el('default_tool').value,
      default_model: optValue(f, 'default_model'),
      default_permissions: el('default_permissions').value,
    };
    // A missing or archived default that was left alone is not sent back: the store rejects it.
    const agentSel = el('default_agent');
    if (agentSel.value && agentSel.value !== agentSel.dataset.stale) body.default_agent = agentSel.value;
    return body;
  },
  advanced(f) {
    const check = f.elements.namedItem('automatic_check_ins');
    return { extra_deny: f.elements.namedItem('extra_deny').value.split(/\r?\n/).map((x) => x.trim()).filter(Boolean),
      ...(check.checked !== check.defaultChecked ? { automatic_check_ins: check.checked } : {}) };
  },
};

const legacyShown = () => ls.get(K.legacySchedules, false) === true;

function paintAdvanced() {
  $('#technical-default').checked = String(ls.get(K.technicalOpen, '')) === '1';
  for (const fold of [$('#clis-technical'),$('#watches-technical')]) {
    if (fold.dataset.preference !== String($('#technical-default').checked)) {
      fold.open = $('#technical-default').checked;
      fold.dataset.preference = String(fold.open);
    }
  }
  $('#legacy-toggle').checked = legacyShown();
  $('#legacy-schedules').hidden = !legacyShown();
}

async function loadSettingsExtras() {
  const seq = st.seq;
  const [settings, health, mcpKey] = await Promise.allSettled([api('GET', '/api/settings'), api('GET', '/api/health'), api('GET', '/api/mcp/key')]);
  if (seq !== st.seq) return;
  if (settings.status === 'fulfilled') st.extra = settings.value.settings || settings.value;
  else if (settings.reason?.code !== 'connection_changed') toast(`Couldn’t load settings: ${settings.reason?.message}`, 'error');
  if (health.status === 'fulfilled') st.version = String(health.value?.version || '');
  if (mcpKey.status === 'fulfilled') st.mcpKey = mcpKey.value;
  renderSettings();
}

function renderMcpKeyStatus() {
  const statusEl = $('#mcp-key-status');
  const genBtn = $('#btn-mcp-key-gen');
  const revBtn = $('#btn-mcp-key-revoke');
  const listEl = $('#mcp-key-list');
  if (!statusEl) return;
  const info = st.mcpKey || { configured: false, endpoint: `${location.origin}/mcp`, keys: [] };
  const keys = Array.isArray(info.keys) ? info.keys : [];
  const plural = keys.length === 1 ? '' : 's';
  statusEl.textContent = keys.length
    ? `Endpoint: ${info.endpoint} · ${keys.length} active key${plural}`
    : `Endpoint: ${info.endpoint} · Not enabled yet`;
  if (genBtn) genBtn.textContent = keys.length ? 'Add MCP key' : 'Generate MCP key';
  // Revoking everything is a deliberate act: with several keys, revoke them one by one.
  if (revBtn) revBtn.hidden = keys.length !== 1;
  if (!listEl) return;
  listEl.replaceChildren(...keys.map((k) => {
    const row = document.createElement('div');
    row.style.cssText = 'display:flex;align-items:center;gap:8px;justify-content:space-between;padding:4px 0;border-top:1px solid var(--line, #2a2a2a)';
    const text = document.createElement('span');
    text.className = 'mono';
    const used = k.last_used_at ? new Date(k.last_used_at).toLocaleString() : 'never used';
    text.textContent = `${k.label} · ${used}`;
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'btn btn-sm btn-ghost';
    btn.textContent = 'Revoke';
    btn.dataset.mcpKeyLabel = k.label;
    row.append(text, btn);
    return row;
  }));
}

export function enterSettings(tab) {
  const first = st.tab === null;
  st.tab = tab;
  paintTabs($('#settings-tabs'), 'sp', SETTINGS_TABS, tab, st.focus);
  st.focus = false;
  if (first) {
    st.seq++;
    paintAdvanced();
    loadSettingsExtras();
  }
  renderSettings();
}

// Leaving the page, or the connection, drops what was typed and every in-flight read.
export function leaveSettings() {
  if (st.tab === null) return;
  st.seq++;
  Object.assign(st, { tab: null, extra: {}, version: '', focus: false });
  for (const tab of SETTINGS_TABS) {
    const f = settingsForm(tab);
    f.reset();
    f.dataset.dirty = '';
    f.base = null;
  }
  $('#personalization-error').textContent = '';
  $('#harness-status').textContent = '';
  $('[data-agents-told]').textContent = '';
  $('[data-powered-by]').textContent = '';
}

const DRIVER_HINTS = {
  'opencode-server': 'Dispatch-only. Send prompts and collect results from OpenCode Server v1 or v2. Enter the server root URL to fetch its models. Choose Krino Relay for live worker tools.',
  relay: 'Pair a machine first with krino machine. Set a provider/model on the agent for OpenCode. It runs in its own process with Krino worker tools and no shell access. Custom CLIs must support relay input and permission flags.',
  'opencode-acp': 'Runs a local OpenCode CLI process over ACP stdio with isolated configuration under Krino’s state directory.',
  'custom-acp': 'Runs any ACP-compatible local CLI command over stdio. Provide the command, arguments, and optional environment variables.',
  copilot: 'Runs GitHub Copilot CLI locally. Leave executable blank to detect automatically from PATH.',
  agency: 'Runs Agency CLI locally. Leave executable blank to detect automatically from PATH.',
};

const runtimeMachineChoices = () => Array.isArray(st.extra?.machine_choices) ? st.extra.machine_choices : null;
const relayMachine = (id) => runtimeMachineChoices()?.find((m) => m.id === id);
const relayMachineUnavailable = (rt) => rt.driver === 'relay' && Boolean(rt.config?.machine_id)
  && runtimeMachineChoices() !== null && !relayMachine(rt.config.machine_id);

function relayMachineLabel(id) {
  const machine = relayMachine(id);
  return machine ? `${machine.name} (${machine.id})` : `${id} (${runtimeMachineChoices() === null ? 'not listed' : 'unavailable'})`;
}

function runtimeSummary(rt) {
  const cfg = rt.config || {};
  const bits = [];
  if (rt.driver === 'opencode-server') {
    if (cfg.url) bits.push(cfg.url);
    if (cfg.default_workdir) bits.push(`dir: ${cfg.default_workdir}`);
    const ak = cfg.auth_kind || 'none';
    if (ak === 'none') bits.push('auth: none');
    else if (cfg.secret_env) bits.push(`auth: ${ak} ($${cfg.secret_env})`);
    else if (cfg.has_secret) bits.push(`auth: ${ak} (saved)`);
    else bits.push(`auth: ${ak} (missing credential)`);
  } else if (rt.driver === 'relay') {
    bits.push(cfg.machine_id ? relayMachineLabel(cfg.machine_id) : 'Direct relay URL', cfg.cli || 'No CLI configured');
    bits.push(cfg.worker_tools ? 'Worker tools enabled' : 'Dispatch-only');
    if (cfg.default_workdir) bits.push(cfg.default_workdir);
  } else if (rt.driver === 'custom-acp') {
    const args = Array.isArray(cfg.args) ? cfg.args.join(' ') : '';
    bits.push([cfg.executable || '(command)', args].filter(Boolean).join(' '));
  } else {
    bits.push(cfg.executable || 'auto-detected from PATH');
  }
  return bits.join(' · ');
}

function runtimeStatusText(rt) {
  const stObj = rt.status || {};
  const models = Array.isArray(rt.models) ? rt.models : [];
  const relay = rt.driver === 'relay';
  const check = relay ? 'relay connectivity check' : 'test';
  if (relayMachineUnavailable(rt)) return 'Paired machine unavailable. Choose a registered machine or keep the saved ID.';
  if (stObj.ok === false) return `Last ${check} failed${stObj.error || stObj.note ? `: ${stObj.error || stObj.note}` : ''}`;
  if (stObj.ok === true) {
    const note = stObj.note || (models.length ? `${plural(models.length, 'model')} available` : '');
    return `Last ${check} passed${note ? ` · ${note}` : ''}${relay ? ' · CLI execution not tested' : ''}`;
  }
  return rt.driver === 'opencode-server' ? 'Not tested yet — click Test to fetch models' : 'Not tested yet — click Test to verify';
}

function syncRuntimesInState(updated) {
  if (!updated) return;
  const upsert = (arr) => {
    const list = Array.isArray(arr) ? arr.slice() : [];
    const idx = list.findIndex((r) => r.id === updated.id);
    if (idx >= 0) list[idx] = updated; else list.push(updated);
    return list;
  };
  if (store.desk) store.desk.runtimes = upsert(store.desk.runtimes);
  if (st.extra) st.extra.runtimes = upsert(st.extra.runtimes);
}

function removeRuntimeFromState(id) {
  if (store.desk && Array.isArray(store.desk.runtimes)) {
    store.desk.runtimes = store.desk.runtimes.filter((r) => r.id !== id);
  }
  if (st.extra && Array.isArray(st.extra.runtimes)) {
    st.extra.runtimes = st.extra.runtimes.filter((r) => r.id !== id);
  }
}

async function testRuntimeById(rt, btn) {
  const statusEl = $('#harness-status');
  if (statusEl) statusEl.textContent = '';
  const seq = st.seq;
  const connection = auth.generation;
  let failed = false;
  const path = `/api/runtimes/${enc(rt.id)}`;
  let res = await act(btn, () => api('POST', `${path}/test`, {}),
    (r) => `${rt.name}: ${runtimeStatusText(r.runtime || rt)}`,
    () => { failed = true; });
  // A failure is persisted by the API even though the Test response is an HTTP error.
  if (failed && seq === st.seq && auth.generation === connection) {
    res = await api('GET', path).catch(() => null);
  }
  if (res?.runtime && seq === st.seq && auth.generation === connection) {
    const current = (st.extra?.runtimes || runtimeList()).find((r) => r.id === rt.id);
    if (current && sigOf(current.config) !== sigOf(res.runtime.config)) return;
    syncRuntimesInState(res.runtime);
    if (statusEl) statusEl.textContent = `${rt.name}: ${runtimeStatusText(res.runtime)}`;
    renderSettings();
    pollSoon();
  }
}

function renderRelayPairingHint() {
  const hint = $('#relay-pairing-hint');
  if (!hint) return;
  const choices = runtimeMachineChoices();
  hint.hidden = !(Array.isArray(choices) && choices.length === 0);
}

function renderRuntimes() {
  const box = $('#runtimes-list');
  if (!box) return;
  const list = Array.isArray(st.extra?.runtimes) && st.extra.runtimes.length ? st.extra.runtimes : runtimeList();
  const sig = sigOf(list, runtimeMachineChoices());
  if (box.dataset.sig === sig || busy(box)) return;
  box.dataset.sig = sig;
  const cards = list.map((rt) => {
    const models = Array.isArray(rt.models) ? rt.models : [];
    const stObj = rt.status || {};
    const okBadge = relayMachineUnavailable(rt)
      ? h('span', { class: 'badge badge-needs' }, 'Unavailable')
      : stObj.ok === true
        ? h('span', { class: 'badge badge-running' }, rt.driver === 'relay' ? 'Connected' : stObj.version ? `v${stObj.version}` : 'Verified')
        : stObj.ok === false
          ? h('span', { class: 'badge badge-needs' }, 'Check')
          : h('span', { class: 'badge' }, 'Not tested');
    const testBtn = h('button', { type: 'button', class: 'btn btn-sm', onclick: () => testRuntimeById(rt, testBtn) },
      rt.capabilities?.discovers_models ? 'Test & fetch models' : 'Test');
    const editBtn = h('button', { type: 'button', class: 'btn btn-sm', onclick: () => openRuntimeDialog(rt) }, 'Configure');
    const delBtn = confirmBtn({
      key: `runtime:${rt.id}`,
      cls: 'btn btn-sm btn-ghost',
      label: 'Remove',
      armedLabel: 'Confirm remove',
      run: async () => {
        const res = await act(delBtn, () => api('DELETE', `/api/runtimes/${enc(rt.id)}`), `${rt.name} removed`, (err) => {
          // Agents (or the default CLI) still point here: offer to move them in the same step.
          if (err.code === 'RUNTIME_IN_USE') openRuntimeMoveDialog(rt);
        });
        if (!res) return;
        removeRuntimeFromState(rt.id);
        box.dataset.sig = '';
        renderSettings();
        pollSoon();
      },
    });
    return h('article', { class: 'card', style: 'padding:12px 14px' },
      h('div', { class: 'page-head', style: 'margin-bottom:6px;gap:8px;align-items:center' },
        h('div', { class: 'grow' },
          h('div', { style: 'display:flex;gap:8px;align-items:center;flex-wrap:wrap' },
            h('strong', null, rt.name),
            h('span', { class: 'chip' }, DRIVER_LABEL[rt.driver] || rt.driver),
            okBadge,
            models.length ? h('span', { class: 'chip' }, plural(models.length, 'model')) : null),
          h('p', { class: 'hint mono', style: 'margin:4px 0 0' }, runtimeSummary(rt)),
          h('p', { class: 'hint', style: 'margin:2px 0 0' }, runtimeStatusText(rt),
            !relayMachineUnavailable(rt) && stObj.checked_at ? [' · ', timeEl(stObj.checked_at)] : null)),
        h('div', { class: 'page-actions', style: 'gap:6px;flex-wrap:wrap' }, testBtn, editBtn, delBtn)));
  });
  box.replaceChildren(...cards);
}

let movingRuntime = null;

function openRuntimeMoveDialog(rt) {
  const others = runtimeList().filter((r) => r.id !== rt.id);
  const dlg = $('#dlg-runtime-move');
  if (!others.length || !dlg) return; // Nothing to move to; the error toast already explains why.
  movingRuntime = rt;
  const hint = $('#runtime-move-hint');
  if (hint) hint.textContent = `${rt.name} is still the runtime for some agents or the default CLI. Pick the runtime that takes them over; ${rt.name} is removed in the same step.`;
  const sel = dlg.querySelector('[name="target"]');
  sel.replaceChildren(...others.map((r) => h('option', { value: r.id }, `${r.name} · ${DRIVER_LABEL[r.driver] || r.driver}`)));
  dlg.showModal();
}

let modelTierScope = 'global';

function tierControlForScope(rt, tierName, currentVal) {
  const models = rt && Array.isArray(rt.models) ? rt.models : [];
  if (!models.length) {
    return h('input', {
      name: `tier_val_${tierName}`,
      value: currentVal || '',
      autocomplete: 'off',
      spellcheck: 'false',
      placeholder: rt ? 'Use global fallback' : 'Optional global fallback model ID',
    });
  }
  const CUSTOM = '__custom';
  const ids = new Set(models.map((m) => m.id));
  const isCustom = Boolean(currentVal && !ids.has(currentVal));
  const sel = h('select', { name: `tier_sel_${tierName}` },
    h('option', { value: '' }, 'Use global fallback'),
    ...models.map((m) => h('option', { value: m.id, selected: m.id === currentVal }, `${m.name || m.id}${m.free ? ' (free)' : ''} · ${m.id}`)),
    h('option', { value: CUSTOM, selected: isCustom }, 'Custom model ID…'));
  const customInput = h('input', {
    name: `tier_custom_${tierName}`,
    value: isCustom ? currentVal : '',
    autocomplete: 'off',
    spellcheck: 'false',
    placeholder: 'Model ID',
    hidden: !isCustom,
  });
  sel.addEventListener('change', () => {
    customInput.hidden = sel.value !== CUSTOM;
    if (!customInput.hidden) customInput.focus();
  });
  return h('div', { class: 'stack', style: 'gap:6px' }, sel, customInput);
}

function readTierControlForScope(form, rt, tierName) {
  const models = rt && Array.isArray(rt.models) ? rt.models : [];
  if (!models.length) return optValue(form, `tier_val_${tierName}`);
  const sel = form.elements.namedItem(`tier_sel_${tierName}`);
  if (!sel || !sel.value) return null;
  if (sel.value === '__custom') return optValue(form, `tier_custom_${tierName}`);
  return sel.value;
}

function renderTierCatalog() {
  const box = $('#tier-catalog-list');
  if (!box) return;
  const tiers = tierList();
  const sig = sigOf(tiers);
  if (box.dataset.sig === sig) return;
  box.dataset.sig = sig;
  box.replaceChildren(...tiers.map((slug) => {
    const rmBtn = tiers.length > 1
      ? h('button', {
        type: 'button',
        class: 'linkish',
        style: 'margin-left:6px',
        'aria-label': `Remove tier ${slug}`,
        onclick: async () => {
          const next = tiers.filter((t) => t !== slug);
          const res = await act(rmBtn, () => api('POST', '/api/settings', { tier_names: next }), `Removed tier ${slug}`);
          if (res) {
            const saved = res.settings || res;
            st.extra = { ...st.extra, ...saved };
            if (store.desk) store.desk.settings = { ...store.desk.settings, ...saved };
            box.dataset.sig = '';
            const fields = $('#model-tier-fields');
            if (fields) fields.dataset.sig = '';
            renderSettings();
            pollSoon();
          }
        },
      }, '×')
      : null;
    return h('span', { class: 'chip' }, h('strong', null, cap(slug)), ' ', h('span', { class: 'faint mono' }, `tier:${slug}`), rmBtn);
  }));
}

function renderModelsPanel() {
  renderTierCatalog();
  const scopeSel = $('#model-tier-scope');
  const fieldsBox = $('#model-tier-fields');
  const hintEl = $('#model-tier-scope-hint');
  const refreshBtn = $('#btn-refresh-scope-models');
  if (!scopeSel || !fieldsBox) return;
  const list = Array.isArray(st.extra?.runtimes) && st.extra.runtimes.length ? st.extra.runtimes : runtimeList();
  const tiers = tierList();
  if (modelTierScope !== 'global' && !list.some((r) => r.id === modelTierScope)) modelTierScope = 'global';
  const scopeOpts = [
    ['global', 'Global fallback (all CLIs)'],
    ...list.map((r) => [r.id, `${r.name}${(r.models || []).length ? ` (${r.models.length} models)` : ''}`]),
  ];
  if (setSig(scopeSel, sigOf(scopeOpts))) {
    scopeSel.replaceChildren(...scopeOpts.map(([v, label]) => h('option', { value: v }, label)));
  }
  scopeSel.value = modelTierScope;
  const rt = modelTierScope === 'global' ? null : list.find((r) => r.id === modelTierScope) || null;
  if (refreshBtn) refreshBtn.hidden = !(rt && rt.capabilities?.discovers_models);
  if (hintEl) {
    if (!rt) {
      hintEl.textContent = 'Default mappings used whenever a CLI or server does not override a tier.';
    } else if ((rt.models || []).length) {
      hintEl.textContent = `Pick directly from ${rt.name}’s ${plural(rt.models.length, 'live model')}, or leave blank to inherit the global fallback.`;
    } else {
      hintEl.textContent = `${rt.name} does not publish a live model list; type literal model IDs or leave blank to inherit the global fallback.`;
    }
  }
  const currentMap = rt ? (rt.tiers || {}) : (desk().settings?.model_tiers || {});
  const sig = sigOf(modelTierScope, tiers, currentMap, rt ? (rt.models || []).map((m) => m.id) : []);
  if (fieldsBox.dataset.sig === sig || busy(fieldsBox)) return;
  fieldsBox.dataset.sig = sig;
  fieldsBox.replaceChildren(...tiers.map((slug) => h('label', { class: 'field' },
    h('span', null, cap(slug), ' ', h('small', { class: 'mono' }, `tier:${slug}`)),
    tierControlForScope(rt, slug, currentMap?.[slug] || ''))));
}

function renderRuntimeTiers() {
  renderModelsPanel();
}

function renderRuntimeFields(driver, cfg = {}, isEdit = false) {
  const mount = $('#rt-fields');
  const hint = $('#rt-driver-hint');
  if (hint) hint.textContent = DRIVER_HINTS[driver] || '';
  if (!mount) return;
  if (driver === 'opencode-server') {
    const authKind = cfg.auth_kind || (cfg.secret_env || cfg.has_secret ? 'basic' : 'none');
    const secretSource = cfg.secret_env ? 'env' : 'stored';
    const authSel = h('select', { name: 'auth_kind' },
      h('option', { value: 'none', selected: authKind === 'none' }, 'No authentication'),
      h('option', { value: 'basic', selected: authKind === 'basic' }, 'HTTP Basic (username + password)'),
      h('option', { value: 'bearer', selected: authKind === 'bearer' }, 'Bearer token'));
    const sourceSel = h('select', { name: 'secret_source' },
      h('option', { value: 'stored', selected: secretSource === 'stored' }, 'Save password / token in Krino'),
      h('option', { value: 'env', selected: secretSource === 'env' }, 'Read from environment variable'));
    const userRow = h('label', { class: 'field' },
      h('span', null, 'Basic username'),
      h('input', { name: 'username', value: cfg.username || 'opencode', autocomplete: 'off', placeholder: 'opencode' }));
    const secretRow = h('label', { class: 'field' },
      h('span', null, 'Password or token', isEdit && cfg.has_secret ? h('small', null, 'leave blank to keep saved value') : null),
      h('input', { name: 'secret', type: 'password', autocomplete: 'new-password', placeholder: isEdit && cfg.has_secret ? '•••••••• (saved)' : 'Enter password or token' }));
    const envRow = h('label', { class: 'field' },
      h('span', null, 'Environment variable name', h('small', null, 'read from Krino’s process environment')),
      h('input', { name: 'secret_env', value: cfg.secret_env || '', autocomplete: 'off', spellcheck: 'false', placeholder: 'For example OPENCODE_PODMAN_PW' }));
    const authBox = h('div', { class: 'form-grid' }, userRow, h('label', { class: 'field' }, h('span', null, 'Credential source'), sourceSel), secretRow, envRow);
    const syncAuth = () => {
      const ak = authSel.value;
      authBox.hidden = ak === 'none';
      userRow.hidden = ak !== 'basic';
      const useEnv = sourceSel.value === 'env';
      secretRow.hidden = useEnv;
      envRow.hidden = !useEnv;
    };
    authSel.addEventListener('change', syncAuth);
    sourceSel.addEventListener('change', syncAuth);
    syncAuth();
    mount.replaceChildren(
      h('label', { class: 'field' },
        h('span', null, 'Server URL'),
        h('input', { name: 'url', value: cfg.url || '', required: true, autocomplete: 'off', spellcheck: 'false', placeholder: 'http://127.0.0.1:4096 or https://opencode.example.com (root URL; /api suffix optional)' })),
      h('label', { class: 'field' },
        h('span', null, 'Default remote folder', h('small', null, 'optional')),
        h('input', { name: 'default_workdir', value: cfg.default_workdir || '', autocomplete: 'off', spellcheck: 'false', placeholder: '/workspace' })),
      h('label', { class: 'field' }, h('span', null, 'Authentication'), authSel),
      authBox);
  } else if (driver === 'relay') {
    const mode = cfg.adapter === 'opencode' || !isEdit ? 'opencode' : cfg.worker_tools ? 'worker' : 'dispatch';
    const choices = runtimeMachineChoices() || [];
    const savedUnknown = cfg.machine_id && !relayMachine(cfg.machine_id);
    const direct = isEdit && cfg.url && !cfg.machine_id;
    const machineSel = h('select', { name: 'machine_choice', 'aria-label': 'Paired machine', required: true },
      h('option', { value: '' }, 'Choose a paired machine'),
      choices.map((m) => h('option', { value: m.id }, relayMachineLabel(m.id))),
      savedUnknown ? h('option', { value: cfg.machine_id }, relayMachineLabel(cfg.machine_id)) : null,
      direct ? h('option', { value: '__direct' }, 'Keep existing direct relay URL') : null,
      h('option', { value: '__manual' }, 'Enter machine ID manually'));
    machineSel.value = cfg.machine_id || (direct ? '__direct' : '');
    const manualInput = h('input', { name: 'machine_id', value: cfg.machine_id || '', spellcheck: 'false', placeholder: 'worker-a' });
    const manualRow = h('label', { class: 'field' }, h('span', null, 'Machine ID'), manualInput);
    const syncMachine = () => {
      manualRow.hidden = machineSel.value !== '__manual';
      manualInput.required = !manualRow.hidden;
      manualInput.disabled = manualRow.hidden;
    };
    machineSel.addEventListener('change', syncMachine);
    syncMachine();
    mount.replaceChildren(
      h('label', { class: 'field' }, h('span', null, 'Paired machine'), machineSel),
      manualRow,
      h('label', { class: 'field' }, h('span', null, 'Worker mode'),
        h('select', { name: 'relay_mode' },
          h('option', { value: 'opencode', selected: mode === 'opencode' }, 'OpenCode · restricted worker tools'),
          h('option', { value: 'worker', selected: mode === 'worker' }, 'Custom CLI · worker tools'),
          h('option', { value: 'dispatch', selected: mode === 'dispatch' }, 'Custom CLI · dispatch-only'))),
      h('label', { class: 'field' }, h('span', null, 'Remote executable'),
        h('input', { name: 'cli', value: cfg.cli || 'opencode', required: true, spellcheck: 'false' })),
      h('label', { class: 'field' }, h('span', null, 'Default remote folder'),
        h('input', { name: 'default_workdir', value: cfg.default_workdir || '', placeholder: '/srv/project', spellcheck: 'false' })));
  } else if (driver === 'custom-acp') {
    const argsStr = Array.isArray(cfg.args) ? cfg.args.join('\n') : '';
    const envStr = cfg.env && typeof cfg.env === 'object' ? Object.entries(cfg.env).map(([k, v]) => `${k}=${v}`).join('\n') : '';
    mount.replaceChildren(
      h('label', { class: 'field' },
        h('span', null, 'Executable command or path'),
        h('input', { name: 'executable', value: cfg.executable || '', required: true, autocomplete: 'off', spellcheck: 'false', placeholder: 'For example pi or /usr/local/bin/my-agent' })),
      h('label', { class: 'field' },
        h('span', null, 'Arguments', h('small', null, 'one argument per line')),
        h('textarea', { name: 'args', rows: 3, value: argsStr, spellcheck: 'false', placeholder: 'acp' })),
      h('label', { class: 'field' },
        h('span', null, 'Extra environment variables', h('small', null, 'KEY=VALUE per line, optional')),
        h('textarea', { name: 'env', rows: 3, value: envStr, spellcheck: 'false', placeholder: 'MY_API_KEY=...' })));
  } else {
    mount.replaceChildren(
      h('label', { class: 'field' },
        h('span', null, 'Executable path', h('small', null, 'optional — leave blank to auto-detect on PATH')),
        h('input', { name: 'executable', value: cfg.executable || '', autocomplete: 'off', spellcheck: 'false', placeholder: driver === 'opencode-acp' ? 'opencode (from PATH)' : `${driver} (from PATH)` })));
  }
}

function openRuntimeDialog(rt = null) {
  const dlg = $('#dlg-runtime');
  const form = $('#runtime-form');
  if (!dlg || !form) return;
  const isEdit = Boolean(rt);
  $('#runtime-dlg-title').textContent = isEdit ? `Configure ${rt.name}` : 'Add CLI or Server';
  $('#rt-error').textContent = '';
  form.elements.namedItem('id').value = rt?.id || '';
  const drv = $('#rt-driver');
  drv.value = rt?.driver || 'opencode-server';
  drv.disabled = isEdit;
  $('#rt-name').value = rt?.name || '';
  renderRuntimeFields(drv.value, rt?.config || {}, isEdit);
  $('#rt-save').textContent = (isEdit ? 'Save' : 'Add') + (drv.value === 'relay' ? '' : ' & test');
  if (!dlg.open) dlg.showModal();
  $('#rt-name').focus();
}

function collectRuntimeForm(form) {
  const id = form.elements.namedItem('id').value.trim();
  const driver = $('#rt-driver').value;
  const name = $('#rt-name').value.trim();
  if (!name) return { error: 'Give this CLI or server a name.' };
  const config = {};
  if (driver === 'opencode-server') {
    const url = String(form.elements.namedItem('url')?.value || '').trim();
    if (!url) return { error: 'Enter the server URL (for example http://127.0.0.1:4096).' };
    config.url = url;
    const wd = String(form.elements.namedItem('default_workdir')?.value || '').trim();
    if (wd) config.default_workdir = wd;
    const authKind = form.elements.namedItem('auth_kind')?.value || 'none';
    config.auth_kind = authKind;
    if (authKind !== 'none') {
      if (authKind === 'basic') {
        config.username = String(form.elements.namedItem('username')?.value || '').trim() || 'opencode';
      }
      const source = form.elements.namedItem('secret_source')?.value || 'stored';
      if (source === 'env') {
        const envName = String(form.elements.namedItem('secret_env')?.value || '').trim();
        if (!envName) return { error: 'Enter the environment variable name.' };
        config.secret_env = envName;
        config.secret = '';
      } else {
        const secret = String(form.elements.namedItem('secret')?.value || '');
        if (!id && !secret) return { error: 'Enter the password or token, or switch to an environment variable.' };
        if (secret) config.secret = secret;
        config.secret_env = '';
      }
    }
  } else if (driver === 'relay') {
    const target = form.elements.namedItem('machine_choice').value;
    const existing = (st.extra?.runtimes || runtimeList()).find((r) => r.id === id)?.config;
    if (target === '__direct' && existing?.url && !existing.machine_id) {
      config.url = existing.url;
      if (existing.secret_env) config.secret_env = existing.secret_env;
    } else {
      config.machine_id = target === '__manual' ? form.elements.namedItem('machine_id').value.trim() : target;
      if (!config.machine_id) return { error: 'Choose a paired machine or enter its ID.' };
      // A registered machine owns its credentials, not the previously direct runtime.
      if (existing?.url && !existing.machine_id) config.clear_secret = true;
    }
    config.cli = form.elements.namedItem('cli').value.trim();
    if (!config.cli) return { error: 'Enter the remote executable.' };
    const mode = form.elements.namedItem('relay_mode').value;
    config.worker_tools = mode !== 'dispatch';
    if (mode === 'opencode') config.adapter = 'opencode';
    config.default_workdir = form.elements.namedItem('default_workdir').value.trim();
  } else if (driver === 'custom-acp') {
    const exe = String(form.elements.namedItem('executable')?.value || '').trim();
    if (!exe) return { error: 'Enter the executable command or path.' };
    config.executable = exe;
    const argsRaw = String(form.elements.namedItem('args')?.value || '');
    config.args = argsRaw.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
    const envRaw = String(form.elements.namedItem('env')?.value || '');
    const env = {};
    for (const line of envRaw.split(/\r?\n/)) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      const eq = trimmed.indexOf('=');
      if (eq <= 0) return { error: `Invalid environment line "${trimmed}". Use KEY=VALUE.` };
      env[trimmed.slice(0, eq).trim()] = trimmed.slice(eq + 1);
    }
    config.env = env;
  } else {
    const exe = String(form.elements.namedItem('executable')?.value || '').trim();
    if (exe) config.executable = exe;
  }
  return { id, driver, name, config };
}

export function renderSettings() {
  if (st.tab === null || !store.desk) return;
  fillSettings({ ...st.extra, ...desk().settings, runtimes: st.extra?.runtimes || desk().runtimes });
  $('[data-powered-by]').textContent = st.version ? `Powered by Krino ${st.version}` : 'Powered by Krino';
  renderRuntimes();
  renderRelayPairingHint();
  renderRuntimeTiers();
  renderMcpKeyStatus();
  renderWatches();
  renderSchedules();
}

export function setupSettings() {
  const tabs = $('#settings-tabs');
  $('#accent-swatches').replaceChildren(...ACCENT_SWATCHES.map(([hex, name]) => h('label', { class: 'swatch', style: `--swatch:${hex}`, title: `${name} ${hex}` },
    h('input', { type: 'radio', name: 'accent', value: hex, 'aria-label': `${name} ${hex}` }), h('span', { 'aria-hidden': 'true' }))));
  wireTablist(tabs, SETTINGS_TABS, () => st.tab, (tab, focus) => { st.focus = focus; location.hash = settingsHash(tab); });
  $('#btn-settings').addEventListener('click', () => { location.hash = '#/settings'; });
  const personalization = settingsForm('personalization');
  personalization.addEventListener('input', renderTold);
  for (const tab of SETTINGS_TABS) {
    const f = settingsForm(tab);
    f.addEventListener('input', () => { f.dataset.dirty = '1'; });
    f.addEventListener('change', () => { f.dataset.dirty = '1'; });
    f.addEventListener('submit', async (e) => {
      e.preventDefault();
      if (tab === 'models') {
        const list = Array.isArray(st.extra?.runtimes) && st.extra.runtimes.length ? st.extra.runtimes : runtimeList();
        const rt = modelTierScope === 'global' ? null : list.find((r) => r.id === modelTierScope) || null;
        const tiers = Object.fromEntries(tierList().map((slug) => [slug, readTierControlForScope(f, rt, slug)]));
        const btn = f.querySelector('[type="submit"]');
        f.dataset.dirty = '';
        if (!rt) {
          const res = await act(btn, () => api('POST', '/api/settings', { model_tiers: tiers }), 'Global tier mappings saved');
          if (!res) { f.dataset.dirty = '1'; return; }
          const saved = res.settings || res;
          st.extra = { ...st.extra, ...saved };
          if (store.desk) store.desk.settings = { ...store.desk.settings, ...saved };
        } else {
          const res = await act(btn, () => api('POST', `/api/runtimes/${enc(rt.id)}`, { tiers }), `${rt.name} tier mappings saved`);
          if (!res?.runtime) { f.dataset.dirty = '1'; return; }
          syncRuntimesInState(res.runtime);
        }
        const fields = $('#model-tier-fields');
        if (fields) fields.dataset.sig = '';
        renderSettings();
        pollSoon();
        return;
      }
      const body = SETTINGS_BODY[tab](f);
      if (!body) return;
      if (!Object.keys(body).length) { toast('Nothing to save.'); return; }
      const seq = st.seq;
      // Cleared before the request so what is typed while saving is kept, then restored if the save fails.
      f.dataset.dirty = '';
      const res = await act(f.querySelector('[type="submit"]'), () => api('POST', '/api/settings', body), 'Settings saved');
      if (seq !== st.seq) return;
      if (!res) { f.dataset.dirty = '1'; return; }
      const saved = res.settings || res;
      st.extra = { ...st.extra, ...saved };
      if (store.desk) store.desk.settings = { ...store.desk.settings, ...saved };
      if (tab === 'personalization') {
        f.base = { ...f.base, ...body };
        applyAccent(body.accent || f.base.accent);
      }
      renderSettings();
    });
  }
  $('#model-tier-scope')?.addEventListener('change', (e) => {
    modelTierScope = e.target.value || 'global';
    const fields = $('#model-tier-fields');
    if (fields) fields.dataset.sig = '';
    const f = settingsForm('models');
    if (f) f.dataset.dirty = '';
    renderModelsPanel();
  });
  $('#btn-refresh-scope-models')?.addEventListener('click', async (e) => {
    const list = Array.isArray(st.extra?.runtimes) && st.extra.runtimes.length ? st.extra.runtimes : runtimeList();
    const rt = list.find((r) => r.id === modelTierScope);
    if (rt) {
      await testRuntimeById(rt, e.currentTarget);
      const fields = $('#model-tier-fields');
      if (fields) fields.dataset.sig = '';
      renderModelsPanel();
    }
  });
  $('#tier-add-form')?.addEventListener('submit', async (e) => {
    e.preventDefault();
    const form = e.currentTarget;
    const input = form.elements.namedItem('tier_slug');
    const slug = String(input?.value || '').trim().toLowerCase();
    if (!/^[a-z][a-z0-9_-]{0,31}$/.test(slug)) {
      toast('Tier slug must start with a letter and use lowercase letters, digits, hyphens, or underscores.', 'error');
      input?.focus();
      return;
    }
    const cur = tierList();
    if (cur.includes(slug)) { toast(`Tier "${slug}" already exists.`, 'info'); return; }
    const res = await act(form.querySelector('[type="submit"]'), () => api('POST', '/api/settings', { tier_names: [...cur, slug] }), `Added tier ${slug}`);
    if (res) {
      const saved = res.settings || res;
      st.extra = { ...st.extra, ...saved };
      if (store.desk) store.desk.settings = { ...store.desk.settings, ...saved };
      input.value = '';
      $('#tier-catalog-list').dataset.sig = '';
      $('#model-tier-fields').dataset.sig = '';
      renderSettings();
      pollSoon();
    }
  });
  $('#technical-default').addEventListener('change', (e) => {
    if (e.target.checked) ls.set(K.technicalOpen, 1); else ls.del(K.technicalOpen);
    paintAdvanced();
  });
  $('#legacy-toggle').addEventListener('change', (e) => {
    if (e.target.checked) ls.set(K.legacySchedules, true); else ls.del(K.legacySchedules);
    paintAdvanced();
  });
  $('#btn-sign-out')?.addEventListener('click', async (e) => {
    await act(e.currentTarget, () => api('POST', '/api/auth/logout', {}), 'Signed out');
    location.reload();
  });
  $('#form-access-code')?.addEventListener('submit', async (e) => {
    e.preventDefault();
    const form = e.currentTarget;
    const current_code = String(form.elements.namedItem('current_code')?.value || '').trim();
    const new_code = String(form.elements.namedItem('new_code')?.value || '').trim();
    if (new_code.length < 6) { toast('New access code must be at least 6 characters.', 'error'); return; }
    const res = await act(form.querySelector('[type="submit"]'), () => api('POST', '/api/auth/change', { current_code, new_code }), 'Access code updated');
    if (res) { auth.cookie = true; form.reset(); }
  });
  $('#btn-mcp-key-gen')?.addEventListener('click', async (e) => {
    const label = String($('#mcp-key-label')?.value || '').trim();
    const res = await act(e.currentTarget, () => api('POST', '/api/mcp/key', label ? { label } : {}), 'MCP key created - copy it now');
    if (res?.snippet) {
      const info = await api('GET', '/api/mcp/key').catch(() => null);
      st.mcpKey = info || { configured: true, endpoint: res.endpoint, keys: [] };
      const pre = $('#mcp-key-snippet');
      if (pre) { pre.textContent = JSON.stringify(res.snippet, null, 2); pre.hidden = false; }
      const field = $('#mcp-key-label');
      if (field) field.value = '';
      renderMcpKeyStatus();
    }
  });
  $('#mcp-key-list')?.addEventListener('click', async (e) => {
    const btn = e.target.closest('[data-mcp-key-label]');
    if (!btn) return;
    const label = btn.dataset.mcpKeyLabel;
    const res = await act(btn, () => api('DELETE', `/api/mcp/key?label=${encodeURIComponent(label)}`), `MCP key "${label}" revoked`);
    if (!res) return;
    st.mcpKey = await api('GET', '/api/mcp/key').catch(() => st.mcpKey);
    renderMcpKeyStatus();
  });
  $('#btn-mcp-key-revoke')?.addEventListener('click', async (e) => {
    const only = (st.mcpKey?.keys || [])[0];
    const path = only ? `/api/mcp/key?label=${encodeURIComponent(only.label)}` : '/api/mcp/key';
    const res = await act(e.currentTarget, () => api('DELETE', path), 'MCP key revoked');
    if (res) {
      st.mcpKey = await api('GET', '/api/mcp/key').catch(() => null);
      const pre = $('#mcp-key-snippet');
      if (pre) { pre.textContent = ''; pre.hidden = true; }
      renderMcpKeyStatus();
    }
  });
  $('#btn-add-runtime')?.addEventListener('click', () => openRuntimeDialog(null));
  $('#btn-copy-relay-pairing')?.addEventListener('click', async () => {
    const status = $('#relay-pairing-status');
    const command = $('#relay-pairing-command')?.textContent || '';
    if (!command) return;
    try {
      await navigator.clipboard.writeText(command);
      if (status) status.textContent = 'Command copied.';
    } catch {
      if (status) status.textContent = 'Could not copy. Select the command and copy it manually.';
    }
  });
  $('#rt-driver')?.addEventListener('change', (e) => {
    renderRuntimeFields(e.target.value, {}, false);
    $('#rt-save').textContent = e.target.value === 'relay' ? 'Add' : 'Add & test';
  });
  $('#runtime-form')?.addEventListener('submit', async (e) => {
    e.preventDefault();
    const form = e.currentTarget;
    const errEl = $('#rt-error');
    errEl.textContent = '';
    const parsed = collectRuntimeForm(form);
    if (parsed.error) { errEl.textContent = parsed.error; return; }
    const btn = $('#rt-save');
    if (!parsed.id) {
      const res = await act(btn, () => api('POST', '/api/runtimes', {
        name: parsed.name, driver: parsed.driver, config: parsed.config, auto_test: parsed.driver !== 'relay',
      }), (r) => {
        const n = (r.runtime?.models || []).length;
        return n ? `${parsed.name} added · ${plural(n, 'model')} fetched` : `${parsed.name} added`;
      });
      if (!res?.runtime) return;
      syncRuntimesInState(res.runtime);
      $('#dlg-runtime').close();
      $('#runtimes-list').dataset.sig = '';
      const mtf = $('#model-tier-fields'); if (mtf) mtf.dataset.sig = '';
      renderSettings();
      pollSoon();
    } else {
      const res = await act(btn, () => api('POST', `/api/runtimes/${enc(parsed.id)}`, {
        name: parsed.name, config: parsed.config,
      }), parsed.driver === 'relay' ? `${parsed.name} saved` : undefined);
      if (!res?.runtime) return;
      syncRuntimesInState(res.runtime);
      if (parsed.driver !== 'relay') {
        const tested = await act(btn, () => api('POST', `/api/runtimes/${enc(parsed.id)}/test`, {}),
          (r) => {
            const n = (r.runtime?.models || []).length;
            return n ? `${parsed.name} saved · ${plural(n, 'model')} fetched` : `${parsed.name} saved & verified`;
          });
        if (tested?.runtime) syncRuntimesInState(tested.runtime);
      }
      $('#dlg-runtime').close();
      $('#runtimes-list').dataset.sig = '';
      const mtf = $('#model-tier-fields'); if (mtf) mtf.dataset.sig = '';
      renderSettings();
      pollSoon();
    }
  });
  $('#runtime-move-form')?.addEventListener('submit', async (e) => {
    e.preventDefault();
    const rt = movingRuntime;
    if (!rt) return;
    const target = e.currentTarget.querySelector('[name="target"]')?.value;
    if (!target) return;
    const btn = $('#runtime-move-save');
    const res = await act(btn, () => api('DELETE', `/api/runtimes/${enc(rt.id)}?reassign=${enc(target)}`),
      (r) => `${rt.name} removed; its agents now use ${runtimeById(target)?.name || target}`);
    if (!res) return;
    movingRuntime = null;
    $('#dlg-runtime-move').close();
    removeRuntimeFromState(rt.id);
    const box = $('#runtimes-list');
    if (box) box.dataset.sig = '';
    const mtf = $('#model-tier-fields'); if (mtf) mtf.dataset.sig = '';
    renderSettings();
    pollSoon();
  });
  $('#dlg-runtime-move')?.addEventListener('close', () => { movingRuntime = null; });
  let selection;
  $('#claude-task').addEventListener('toggle', (e) => {
    selection = e.currentTarget.open ? desk().settings?.generic_harness : null;
    if (!selection) return;
    $('#claude-disclosure').textContent = `Only the text below goes to Claude via ${selection.executable} using ${selection.model}. ${selection.secret_env ? 'The configured provider key is supplied to the CLI. ' : ''}No project files, conversation history, tools or MCP are provided. Provider charges and data policies may apply.`;
  });
  $('#generic-text').addEventListener('click', async (e) => {
    if (!selection) return;
    $('#generic-result').textContent = '';
    const text = $('#claude-prompt').value;
    const result = await act(e.currentTarget, () => api('POST', '/api/harnesses/generic/text', { text, selection }));
    if (result) $('#generic-result').textContent = result.exit_code === 0 && typeof result.text === 'string'
      ? result.text : 'No verified text result.';
  });
}

export function setupDialogs() {
  for (const dlg of $$('dialog')) {
    dlg.addEventListener('click', (e) => { if (e.target === dlg) dlg.close(); });
    for (const b of $$('[data-close]', dlg)) b.addEventListener('click', () => dlg.close());
  }
  $('#dlg-task').addEventListener('close', () => {
    ui.taskOpen = null;
    taskView.seq++;
    Object.assign(taskView, { id: null, detail: null, loading: false, error: null, lastLoad: 0 });
    $('#task-body').dataset.sig = '';
  });
}

// ---------- agents (#/agents) ----------

export const MODE_LABEL = { fresh: 'Fresh per mission', standing: 'Standing' };
export const MODE_HINT = {
  fresh: 'A fresh conversation for each mission, so missions can run side by side.',
  standing: 'One conversation per agent and project, reused after work settles. Routines and other separate runs do not share it.',
};
export const modeHint = (a) => (a.builtin === 'assistant' ? 'One conversation that keeps its context.' : MODE_HINT[a.mode] || '');
export const PERM_SHORT = {
  guarded: 'Full tools, but it asks before publishing or contacting anyone.',
  autopilot: 'May publish without a separate publishing prompt. Folder grants and tool restrictions still apply.',
  'read-only': 'It investigates and reports without changing files.',
};
export const KIND_LABEL = { plugin: 'Plugin', skills: 'Skills', mcp: 'MCP', pack: 'Pack', agent: 'Agent', workflow: 'Workflow', 'task-template': 'Task template', skill: 'Skill', 'relay-pack': 'Relay pack' };
export const KIND_ICON = { plugin: 'plug', skills: 'book', mcp: 'server', pack: 'pack', agent: 'bot', workflow: 'flow', 'task-template': 'task', skill: 'book', 'relay-pack': 'server' };
// Release numbers read "v1.2.0"; anything else (a content hash) is shown as it is.
export const ver = (v) => (v == null || v === '' ? '' : /^\d+(\.\d+)*([-+][\w.-]+)?$/.test(String(v)) ? `v${v}` : String(v));

export function initials(name) {
  const words = String(name || '?').trim().split(/\s+/).filter(Boolean);
  return ((words[0]?.[0] || '?') + (words.length > 1 ? words[1][0] : '')).toUpperCase();
}

export function avatar(a, cls = '') {
  return h('span', { class: `avatar${a?.builtin ? ' builtin' : ''}${cls ? ` ${cls}` : ''}`, 'aria-hidden': 'true' },
    a?.builtin ? icon('sparkle') : a ? initials(a.name) : icon('plus'));
}

export function agentBadges(a) {
  return [
    isDefaultAgent(a) ? h('span', { class: 'badge badge-plain badge-accent', title: 'Missions that name no agent go to this one' }, 'Default') : null,
    a.builtin ? h('span', { class: 'badge badge-plain badge-info' }, 'Built in') : null,
    a.archived ? h('span', { class: 'badge badge-plain badge-stopped' }, 'Archived') : null,
  ];
}

export function kindBadge(kind) {
  return h('span', { class: `kind-badge kind-${kind || 'plugin'}` }, KIND_LABEL[kind] || cap(kind || 'add-on'));
}

export function addonChip(id) {
  const ad = addonById(id);
  const kind = ad?.kind || 'plugin';
  return h('span', { class: `chip chip-addon kind-${kind}`, title: ad ? `${KIND_LABEL[kind] || kind}: ${ad.name}` : `${id} (not in the library)` },
    icon(KIND_ICON[kind] || 'plug', 'ico-xs'), h('span', { class: 'chip-text' }, ad?.name || id));
}

export function agentFacts(a) {
  const settings = desk().settings || {};
  const tool = a.tool || settings.default_tool || 'copilot';
  const [machine, cli] = runtimeDestination(runtimeById(tool), tool);
  const model = resolveModelSpec('', a.model, settings.default_model, runtimeTiers(tool));
  const permissions = a.permissions || settings.default_permissions || 'guarded';
  return [
    h('span', { class: 'chip', title: 'Configured CLI, machine and model. A running conversation shows the model it actually started with.' }, icon('cpu', 'ico-xs'), h('span', { class: 'chip-text' }, `${cli} · ${machine} · ${model.model ? `${model.model} (configured)` : (model.ok ? 'CLI default' : 'Check model')}`)),
    h('span', { class: `chip${permissions === 'autopilot' ? ' chip-warn' : ''}`, title: PERM_SHORT[permissions] || '' }, icon('shield', 'ico-xs'), permLabel(permissions)),
    h('span', { class: 'chip', title: modeHint(a) }, icon(a.mode === 'standing' ? 'resume' : 'layers', 'ico-xs'), MODE_LABEL[a.mode] || cap(a.mode || 'fresh')),
    a.project ? h('span', { class: 'chip', title: `Home project: ${wsPath(a.project)}` }, icon('folder', 'ico-xs'), h('span', { class: 'chip-text' }, wsName(a.project))) : null,
  ];
}

export function agentCounts(a) {
  const working = count(a.working);
  const open = count(a.missions_open);
  return [
    h('span', { class: `ac-count${working ? ' run' : ''}` }, h('span', { class: 'dot' }), `${working} working`),
    h('span', { class: 'ac-count' }, `${plural(open, 'mission')} open`),
  ];
}

export function rosterCard(a) {
  const ids = Array.isArray(a.addons) ? a.addons : [];
  return h('article', { class: `card agent-card${a.archived ? ' archived' : ''}${a.builtin ? ' builtin' : ''}` },
    h('a', { class: 'ac-profile', href: `#/agents/${enc(a.id)}` },
      h('div', { class: 'ac-head' },
        avatar(a),
        h('div', { class: 'grow' },
          h('div', { class: 'ac-name' }, h('span', { class: 'n' }, a.name || a.id), agentBadges(a)),
          h('div', { class: 'ac-role' }, a.role || 'No role yet.'))),
      h('div', { class: 'ac-facts' }, agentFacts(a)),
      h('div', { class: 'ac-addons' }, ids.length ? ids.map(addonChip) : h('span', { class: 'muted' }, 'No add-ons'))),
    h('div', { class: 'ac-foot' }, agentCounts(a),
      !a.archived && !a.builtin ? h('button', { type: 'button', class: 'btn btn-sm ac-assign', 'aria-label': `Assign to ${a.name || a.id}`, onclick: () => openNewWork('', false, a.id) }, 'Assign') : null));
}

export function renderAgentsPage() {
  const all = agentList();
  const archived = all.filter((a) => a.archived).length;
  $('#ag-archived-row').hidden = !archived && !ui.showArchived;
  $('#ag-archived').checked = ui.showArchived;
  $('#ag-archived-label').textContent = archived ? `Show archived (${archived})` : 'Show archived';
  const rank = (a) => (a.archived ? 3 : a.builtin ? 2 : isDefaultAgent(a) ? 0 : 1);
  const shown = all.filter((a) => ui.showArchived || !a.archived).sort((x, y) => (rank(x) - rank(y)) || byName(x, y));
  const s = desk().settings || {};
  const items = shown.map((a) => ({
    key: `a:${a.id}`,
    sig: sigOf(a, isDefaultAgent(a), (a.addons || []).map((id) => [addonById(id)?.name, addonById(id)?.kind]), s.default_tool, s.default_model, s.default_permissions, s.model_tiers, runtimeById(a.tool || s.default_tool || 'copilot'), desk().machine_choices, wsName(a.project)),
    render: () => rosterCard(a),
  }));
  if (!items.length) {
    items.push({ key: 'empty', sig: 'e', render: () => emptyEl('bot', 'No agents yet.', `Create one, or ask ${personal().assistant} to set one up.`, h('a', { class: 'btn btn-sm', href: '#/agents/new' }, icon('plus'), 'New agent')) });

  }
  reconcile($('#agents-roster'), items);
}

// ---------- agent page (#/agents/<id>, #/agents/new) ----------

export const ap = { id: null, detail: null, loading: false, error: null, dirty: false, testTask: null, seq: 0, timer: 0, lastLoad: 0, title: '' };

export function enterAgentPage(id) {
  if (ap.id === id) return;
  leaveAgentPage();
  ap.id = id;
  ap.title = id === 'new' ? 'New agent' : agentById(id)?.name || 'Agent';
  $('#agent-page').replaceChildren(
    h('div', { id: 'ae-head' }),
    h('div', { class: 'ae-grid' }, h('div', { id: 'ae-form' }), h('div', { class: 'ae-side' }, h('div', { id: 'ae-preview' }), h('div', { id: 'ae-activity' }))));
  if (id !== 'new') {
    loadAgent(true);
    ap.timer = setInterval(() => { if (!document.hidden && !ap.dirty) loadAgent(false); }, 10000);
  }
  renderAgentPage();
}

export function leaveAgentPage() {
  clearInterval(ap.timer);
  ap.seq++;
  Object.assign(ap, { id: null, detail: null, loading: false, error: null, dirty: false, testTask: null, timer: 0, lastLoad: 0, title: '' });
}

export async function loadAgent(initial) {
  const id = ap.id;
  if (!id || id === 'new' || ap.loading) return;
  ap.loading = true;
  const seq = ++ap.seq;
  try {
    const d = await api('GET', `/api/agents/${enc(id)}`);
    if (seq !== ap.seq) return;
    ap.detail = d;
    ap.error = null;
    for (const t of d.missions || []) ui.taskCache.set(String(t.id), t);
  } catch (err) {
    if (seq !== ap.seq) return;
    ap.error = err;
    if (initial && err.status !== 404) toast(err.message, 'error', err.code && !/^http_/.test(err.code) ? err.code : '');
  } finally {
    if (seq === ap.seq) {
      ap.loading = false;
      ap.lastLoad = Date.now();
      renderAgentPage();
    }
  }
}

export function renderAgentPage() {
  const id = ap.id;
  const head = $('#ae-head');
  if (!id || !head) return;
  const isNew = id === 'new';
  if (!isNew && !ap.detail) {
    if (ap.error) {
      const nf = ap.error.status === 404;
      if (setSig(head, sigOf('error', ap.error.message))) {
        head.replaceChildren(emptyEl('alert', nf ? 'There’s no agent here.' : 'Couldn’t load this agent.', nf ? 'It may have been renamed or removed.' : ap.error.message,
          h('a', { class: 'btn btn-sm', href: '#/agents' }, 'All agents')));
      }
    } else if (setSig(head, 'loading')) head.replaceChildren(loadingEl('Loading agent…'));
    return;
  }
  const live = isNew ? null : agentById(id) || ap.detail.agent;
  // Someone else (the assistant, another tab) changed it: catch up unless you're editing.
  if (!isNew && live?.updated_at !== ap.detail.agent?.updated_at && !ap.dirty && !ap.loading && Date.now() - ap.lastLoad > 3000) loadAgent(false);
  ap.title = isNew ? 'New agent' : live.name || id;
  updateTitle();
  renderAgentHead(live, isNew);
  renderAgentForm(isNew ? null : ap.detail.agent, isNew);
  renderAgentPreview(isNew);
  renderAgentActivity(isNew);
}

export async function agentAction(btn, a, action, ok) {
  const res = await act(btn, () => api('POST', `/api/agents/${enc(a.id)}/action`, { action }), ok);
  if (res && ap.id === a.id) loadAgent(false);
  return res;
}

export function testNote(t) {
  const code = t.code || `T-${t.id}`;
  return h('div', { class: 'ae-test', role: 'status' }, icon('check'),
    h('div', { class: 'grow' }, h('b', null, `Test mission ${code} created.`), ' It lists its skills, sub-agents and tools, and changes nothing.'),
    h('div', { class: 'ae-test-actions' },
      h('button', { type: 'button', class: 'btn btn-sm', onclick: () => openTask(t.id) }, 'Open mission'),
      t.owner_session ? h('a', { class: 'btn btn-sm', href: `#/session/${enc(t.owner_session)}` }, 'Open conversation') : null));
}

export function renderAgentHead(a, isNew) {
  const box = $('#ae-head');
  const test = ap.testTask ? taskById(ap.testTask.id) || ap.testTask : null;
  if (!setSig(box, sigOf(isNew, a, isDefaultAgent(a), test && [test.id, test.code, test.status, test.owner_session]))) return;
  if (isNew) {
    box.replaceChildren(h('div', { class: 'card ae-head' }, avatar(null, 'lg'),
      h('div', { class: 'grow' }, h('div', { class: 'ae-title' }, h('h1', null, 'New agent')),
        h('p', { class: 'ae-role' }, 'A reusable teammate: give it a role, a CLI and model, add-ons and permissions. You can test it once it’s saved.'))));
    return;
  }
  const actions = [];
  if (a.builtin) {
    actions.push(h('button', { type: 'button', class: 'btn btn-primary btn-sm', onclick: talkToAssistant }, icon('message'), 'Talk to it'));
  } else if (a.archived) {
    const restore = h('button', { type: 'button', class: 'btn btn-sm' }, icon('resume'), 'Restore');
    restore.addEventListener('click', () => agentAction(restore, a, 'restore', `${a.name} is back on the roster`));
    actions.push(restore);
  } else {
    const testBtn = h('button', { type: 'button', class: 'btn btn-sm', title: 'Give it a short mission: list its skills, sub-agents and tools, and change nothing' }, icon('play'), 'Test');
    testBtn.addEventListener('click', async () => {
      const res = await agentAction(testBtn, a, 'test', (r) => (r.task ? `Test mission ${r.task.code || ''} created` : 'Test started'));
      if (res?.task) { ui.taskCache.set(String(res.task.id), res.task); ap.testTask = res.task; renderAgentPage(); }
    });
    actions.push(testBtn);
    if (!isDefaultAgent(a)) {
      const def = h('button', { type: 'button', class: 'btn btn-sm', title: 'Missions that name no agent go to the default agent' }, icon('star'), 'Make default');
      def.addEventListener('click', () => act(def, () => api('POST', '/api/settings', { default_agent: a.id }), `${a.name} is now the default agent`));
      actions.push(def);
    }
    const archive = confirmBtn({
      key: `archive:${a.id}`, cls: 'btn btn-sm btn-danger', label: 'Archive', armedLabel: 'Confirm archive', iconName: 'archive',
      title: 'Take it off the roster. Its missions and conversations stay.',
      run: (b) => agentAction(b, a, 'archive', `${a.name} archived`),
    });
    // The default agent can't be archived: another agent has to become the default first.
    if (isDefaultAgent(a)) {
      archive.disabled = true;
      archive.title = 'The default agent can’t be archived. Make another agent the default first.';
    }
    actions.push(archive);
  }
  const card = h('div', { class: 'card ae-head' },
    avatar(a, 'lg'),
    h('div', { class: 'grow' },
      h('div', { class: 'ae-title' }, h('h1', null, a.name || a.id), agentBadges(a)),
      a.role ? h('p', { class: 'ae-role' }, a.role) : null,
      h('div', { class: 'ae-counts' }, agentCounts(a))),
    h('div', { class: 'ae-actions' }, actions));
  if (test) card.appendChild(testNote(test));
  box.replaceChildren(card);
}

export function renderAgentForm(base, isNew) {
  const box = $('#ae-form');
  const sig = sigOf(isNew ? 'new' : [base.id, base.updated_at], addonList().map((x) => [x.id, x.name, x.kind, x.version]), !!store.desk);
  if (box.dataset.sig === sig) return;
  if (ap.dirty && box.firstElementChild) return; // never throw away the operator's edits
  box.dataset.sig = sig;
  box.replaceChildren(agentForm(base, isNew));
}

export function optCard(name, value, title, hint, checked, disabled) {
  return h('label', { class: `opt${disabled ? ' disabled' : ''}` },
    h('input', { type: 'radio', name, value, checked, disabled }),
    h('span', { class: 'opt-main' }, h('span', { class: 'opt-title' }, title), h('span', { class: 'opt-hint' }, hint)));
}

export function contentCounts(c) {
  const n = (x) => (Array.isArray(x) ? x.length : 0);
  const bits = [];
  if (n(c.skills)) bits.push(plural(n(c.skills), 'skill'));
  if (n(c.agents)) bits.push(plural(n(c.agents), 'sub-agent'));
  if (n(c.mcp_servers)) bits.push(plural(n(c.mcp_servers), 'MCP server'));
  if (c.hooks) bits.push('hooks');
  if (n(c.policies)) bits.push(plural(n(c.policies), 'policy', 'policies'));
  return bits.join(' · ');
}

export function addonSummary(ad) {
  const c = ad.contents && typeof ad.contents === 'object' ? ad.contents : {};
  return [c.description, contentCounts(c)].filter(Boolean).join(' · ') || 'Nothing listed yet';
}

export function agentForm(base, isNew) {
  const s = desk().settings || {};
  const v = isNew
    ? { name: '', role: '', instructions: '', tool: s.default_tool || 'copilot', model: '', permissions: s.default_permissions || 'guarded', mode: 'fresh', project: '', mcp_off: [], addons: [] }
    : base;
  const builtin = !!v.builtin;
  const tool = v.tool || s.default_tool || 'copilot';
  const rts = runtimeList();
  const picked = new Set(Array.isArray(v.addons) ? v.addons : []);
  const lib = addonList().slice().sort((a, b) => (Number(!!b.builtin) - Number(!!a.builtin)) || byName(a, b));
  const lbl = (text, small) => h('span', null, text, small ? h('small', null, small) : null);
  const sec = (title, ...kids) => h('fieldset', { class: 'ae-sec' }, h('legend', null, title), kids);
  const f = h('form', { class: 'card ae-form', novalidate: true, 'aria-label': isNew ? 'New agent' : `Edit ${v.name}` });
  f.modelPicker = modelPicker({ value: v.model || '', runtimeId: tool, defaultLabel: 'Use the model in Settings → Defaults' });
  const toolOpts = rts.map((r) => h('option', { value: r.id, selected: tool === r.id }, `${r.name} · ${DRIVER_LABEL[r.driver] || r.driver}`));
  if (tool && !rts.some((r) => r.id === tool)) toolOpts.unshift(h('option', { value: tool, selected: true }, toolLabel(tool)));
  const toolSel = h('select', { name: 'tool' }, toolOpts);
  const permsField = h('fieldset', { class: 'field' }, h('legend', null, 'Permissions'),
    h('div', { class: 'opts' }, ['guarded', 'autopilot', 'read-only'].map((p) => optCard('permissions', p, PERM_LABEL[p], PERM_SHORT[p], (v.permissions || 'guarded') === p))));
  const autoNote = h('p', { class: 'hint', hidden: true });
  const dirsWrap = allowedDirsField(v.allowed_dirs, `agent:${v.id || 'new'}`);
  const addonsField = h('fieldset', { class: 'field' }, h('legend', null, 'Add-ons'),
    lib.length
      ? h('div', { class: 'addon-picks' }, lib.map((ad) => h('label', { class: 'addon-pick' },
        h('input', { type: 'checkbox', name: 'addons', value: ad.id, checked: picked.has(ad.id) }),
        h('span', { class: `ad-ico sm kind-${ad.kind}`, 'aria-hidden': 'true' }, icon(KIND_ICON[ad.kind] || 'plug')),
        h('span', { class: 'ap-main' },
          h('span', { class: 'ap-name' }, h('b', null, ad.name || ad.id), kindBadge(ad.kind), ad.version ? h('span', { class: 'faint mono' }, ver(ad.version)) : null),
          h('span', { class: 'ap-desc' }, addonSummary(ad))))))
      : h('p', { class: 'hint' }, 'The library is empty. ', h('a', { href: '#/addons' }, 'Add an add-on'), ' first.'));
  // #11: re-ask on an unclear grouped answer, instead of finishing on an assumption. On unless switched off.
  const followUpField = h('fieldset', { class: 'field' }, h('legend', null, 'Answers'),
    h('label', { class: 'check' },
      h('input', { type: 'checkbox', name: 'follow_up_on_unclear_answers', checked: v.follow_up_on_unclear_answers !== false }),
      h('span', null, 'Ask again when an answer is unclear')),
    h('p', { class: 'hint' }, 'If a grouped answer is incomplete or ambiguous, the agent asks a follow-up question instead of assuming.'));
  const mcpOffField = h('label', { class: 'field' }, lbl('Your MCP servers this agent shouldn’t get', 'comma-separated'),
    h('input', { name: 'mcp_off', value: (v.mcp_off || []).join(', '), autocomplete: 'off', spellcheck: 'false', placeholder: 'For example: github, playwright' }));
  // GitHub connections are scoped to the agent's home project: no
  // project, no grants. The field loads the agent's current grants
  // after the form paints; saves sync them via the grant endpoints.
  const ghWs = workspaceIdForPath(wsPath(v.project));
  const ghField = ghWs ? connectionCheckboxField({ workspaceId: ghWs, selected: [], label: 'GitHub connections' }) : null;
  f.ghConnections = ghField;
  if (ghField && !isNew) {
    api('GET', `/api/agents/${enc(v.id)}/connections`)
      .then((d) => ghField.setSelected((d.connections || []).map((c) => c.id)))
      .catch(() => {});
  }
  const ghSection = ghField ? ghField.root
    : h('p', { class: 'hint' }, 'GitHub connections are granted per project. Give this agent a home project above, save, then grant its GitHub connections here.');
  const remoteCapNote = h('p', { class: 'hint', hidden: true });
  const syncRuntimeUi = () => {
    const rtId = toolSel.value || s.default_tool || 'copilot';
    const caps = runtimeCaps(rtId);
    f.modelPicker.refresh({ runtimeId: rtId });
    const relay = runtimeById(rtId)?.driver === 'relay';
    const autonomous = Boolean(caps.autonomous_cli) && !relay;
    const remote = Boolean(caps.remote_capable);
    permsField.hidden = autonomous;
    autoNote.hidden = !autonomous;
    autoNote.textContent = remote
      ? 'This remote server runs autonomously in its remote working folder using outbound HTTP/SSE.'
      : 'This local ACP CLI runs autonomously in the project workspace with full tool access.';
    dirsWrap.hidden = remote;
    addonsField.hidden = relay || (caps.supports_skills === false && caps.supports_mcp === false);
    mcpOffField.hidden = relay || caps.supports_mcp === false;
    remoteCapNote.hidden = !remote;
    remoteCapNote.textContent = caps.worker_tools
      ? 'Krino worker tools are enabled for each run. Set the remote folder on the Project page.'
      : 'Dispatch only. This runtime can return results but cannot use Krino worker tools. Set the remote folder on the Project page.';
  };
  toolSel.addEventListener('change', syncRuntimeUi);
  f.append(
    sec('Who it is',
      h('div', { class: 'field-row' },
        h('label', { class: 'field' }, lbl('Name'), h('input', { name: 'name', value: v.name || '', maxlength: 60, autocomplete: 'off', spellcheck: 'false', disabled: builtin, placeholder: 'Researcher' })),
        h('label', { class: 'field' }, lbl('Role', 'one line'), h('input', { name: 'role', value: v.role || '', maxlength: 200, autocomplete: 'off', placeholder: 'Finds sources and sums up what they say' }))),
      h('label', { class: 'field' }, lbl('Instructions', 'rules, tone, and what to ask you about'),
        h('textarea', { name: 'instructions', rows: 5, value: v.instructions || '', placeholder: 'For example: cite your sources, keep summaries under a page, and ask before contacting anyone.' }))),
    sec('How it runs',
      h('div', { class: 'field-row' },
        h('label', { class: 'field' }, lbl('CLI / Server'), toolSel),
        h('div', { class: 'field' }, lbl('Model'), f.modelPicker)),
      permsField,
      autoNote,
      h('fieldset', { class: 'field' }, h('legend', null, 'Mode'),
        h('div', { class: 'opts opts-2' }, ['fresh', 'standing'].map((m) => optCard('mode', m,
          MODE_LABEL[m],
          builtin && m === 'standing' ? modeHint(v) : MODE_HINT[m],
          (v.mode || 'fresh') === m, builtin)))),
      followUpField,
      h('label', { class: 'field' }, lbl('Home project', 'optional'),
        h('input', { name: 'project', value: wsPath(v.project), list: 'ws-options', autocomplete: 'off', spellcheck: 'false', disabled: builtin, placeholder: 'None: you pick a folder for each mission' }))),
    sec('What it can use',
      remoteCapNote,
      dirsWrap,
      addonsField,
      mcpOffField,
      ghSection),
  );
  syncRuntimeUi();
  const status = h('span', { class: 'ae-dirty', 'aria-live': 'polite' });
  const save = h('button', { type: 'submit', class: 'btn btn-primary' }, isNew ? 'Create agent' : 'Save');
  const discard = isNew
    ? h('a', { class: 'btn btn-ghost', href: '#/agents' }, 'Cancel')
    : h('button', { type: 'button', class: 'btn btn-ghost', hidden: true }, 'Discard changes');
  if (!isNew) discard.addEventListener('click', () => { ap.dirty = false; $('#ae-form').dataset.sig = ''; renderAgentPage(); });
  f.append(h('div', { class: 'ae-foot' }, status, h('span', { class: 'topbar-spacer' }), discard, save));
  const changed = () => {
    if (!ap.dirty) {
      ap.dirty = true;
      if (!isNew) { status.textContent = 'Unsaved changes'; discard.hidden = false; }
    }
    renderAgentPreview(isNew);
  };
  f.addEventListener('input', changed);
  f.addEventListener('change', changed);
  f.addEventListener('submit', (e) => { e.preventDefault(); saveAgent(f, base, isNew, save); });
  return f;
}

export function collectAgent(f, base) {
  const val = (n) => String(f.elements.namedItem(n)?.value ?? '').trim();
  const radio = (n) => f.querySelector(`input[name="${n}"]:checked`)?.value || null;
  const known = new Set(addonList().map((x) => x.id));
  return {
    name: val('name'),
    role: val('role'),
    instructions: val('instructions'),
    tool: val('tool') || radio('tool'),
    model: f.modelPicker.value || null,
    permissions: radio('permissions'),
    mode: radio('mode'),
    project: val('project') || null,
    mcp_off: val('mcp_off').split(/[,;\n]/).map((x) => x.trim()).filter(Boolean),
    allowed_dirs: directoryLines(val('allowed_dirs')),
    follow_up_on_unclear_answers: !!f.querySelector('input[name="follow_up_on_unclear_answers"]')?.checked,
    // Add-ons missing from the library stay attached; this form can't show them.
    addons: [...$$('input[name="addons"]:checked', f).map((i) => i.value), ...(base?.addons || []).filter((id) => !known.has(id))],
    // GitHub connections, when the form showed them (agent has a home project).
    connections: f.ghConnections ? f.ghConnections.value() : null,
  };
}

// Sync an agent's GitHub grants to exactly the wanted set, after the
// agent itself saved. Failures are surfaced, never silent.
async function syncAgentConnections(agentId, wanted) {
  if (!Array.isArray(wanted)) return;
  let current = [];
  try {
    current = (await api('GET', `/api/agents/${enc(agentId)}/connections`)).connections?.map((c) => c.id) || [];
  } catch (err) {
    toast('Couldn\u2019t read the agent\u2019s GitHub grants: ' + err.message, 'error', err.code);
    return;
  }
  const want = new Set(wanted);
  for (const id of current) {
    if (!want.has(id)) await api('DELETE', `/api/agents/${enc(agentId)}/connections/${enc(id)}`).catch(() => {});
  }
  for (const id of want) {
    if (!current.includes(id)) {
      await api('POST', `/api/agents/${enc(agentId)}/connections`, { connection_id: id })
        .catch((err) => toast('Couldn\u2019t grant that GitHub connection: ' + err.message, 'error', err.code));
    }
  }
}

export const sameList = (a, b) => JSON.stringify([...(a || [])].map(String).sort()) === JSON.stringify([...(b || [])].map(String).sort());

// Only what you changed is sent, so a save never undoes changes made elsewhere meanwhile.
export function agentChanges(base, v) {
  const s = desk().settings || {};
  const was = {
    name: base.name || '', role: base.role || '', instructions: base.instructions || '', tool: base.tool || s.default_tool || 'copilot',
    model: base.model || null, permissions: base.permissions || 'guarded', mode: base.mode || 'fresh', project: wsPath(base.project) || null,
  };
  const out = {};
  for (const k of Object.keys(was)) if ((v[k] ?? null) !== (was[k] ?? null)) out[k] = v[k];
  if (!sameList(v.mcp_off, base.mcp_off)) out.mcp_off = v.mcp_off;
  if (!sameList(v.addons, base.addons)) out.addons = v.addons;
  if (!sameList(v.allowed_dirs, base.allowed_dirs)) out.allowed_dirs = v.allowed_dirs;
  if (v.follow_up_on_unclear_answers !== (base.follow_up_on_unclear_answers !== false)) out.follow_up_on_unclear_answers = v.follow_up_on_unclear_answers;
  return out;
}

export async function saveAgent(f, base, isNew, btn) {
  const v = collectAgent(f, base);
  if (f.modelPicker.incomplete) { f.modelPicker.querySelector('input')?.focus(); toast('Enter a model ID, or pick another model.', 'error'); return; }
  if (!v.name) { f.elements.namedItem('name').focus(); toast('Give the agent a name.', 'error'); return; }
  if (isNew && !v.role) { f.elements.namedItem('role').focus(); toast('Say what the agent does, in one line.', 'error'); return; }
  let body;
  if (isNew) {
    body = { name: v.name, role: v.role, tool: v.tool, permissions: v.permissions, mode: v.mode };
    if (v.instructions) body.instructions = v.instructions;
    if (v.model) body.model = v.model;
    if (v.project) body.project = v.project;
    if (v.mcp_off.length) body.mcp_off = v.mcp_off;
    if (v.addons.length) body.addons = v.addons;
    if (v.allowed_dirs.length) body.allowed_dirs = v.allowed_dirs;
    if (!v.follow_up_on_unclear_answers) body.follow_up_on_unclear_answers = false;
  } else {
    body = agentChanges(base, v);
    if (!Object.keys(body).length) {
      ap.dirty = false;
      $('#ae-form').dataset.sig = '';
      renderAgentPage();
      toast('Nothing changed.', 'info');
      return;
    }
  }
  const res = await act(btn, () => api('POST', isNew ? '/api/agents' : `/api/agents/${enc(base.id)}`, body),
    (r) => (isNew ? `${r.agent?.name || v.name} is on your roster` : `${r.agent?.name || v.name} saved`));
  if (!res) return;
  // The agent saved: sync its GitHub grants before navigating on.
  await syncAgentConnections(res.agent?.id || base?.id, v.connections);
  ap.dirty = false;
  if (isNew) {
    if (res.agent?.id) location.hash = `#/agents/${enc(res.agent.id)}`;
    return;
  }
  if (res.agent && ap.detail) ap.detail.agent = res.agent;
  $('#ae-form').dataset.sig = '';
  renderAgentPage();
  loadAgent(false);
}

export function listRow(label, items, { key, mono = false, limit = 12, hideEmpty = false } = {}) {
  const list = Array.isArray(items) ? items.map(String).filter(Boolean) : [];
  if (!list.length && hideEmpty) return null;
  const long = list.length > limit + 2;
  const open = !!key && ui.listOpen.has(key);
  const shown = long && !open ? list.slice(0, limit) : list;
  const toggle = key && long ? h('button', {
    type: 'button', class: 'linkish pv-more', 'aria-expanded': String(open),
    onclick: () => { if (open) ui.listOpen.delete(key); else ui.listOpen.add(key); render(); },
  }, open ? 'Show fewer' : `Show all ${list.length}`) : null;
  return h('div', { class: 'pv-row' },
    h('div', { class: 'pv-lbl' }, label, list.length ? h('span', { class: 'n' }, String(list.length)) : null),
    list.length
      ? h('div', { class: 'pv-chips' }, shown.map((x) => h('span', { class: `chip${mono ? ' chip-mono' : ''}`, title: x }, h('span', { class: 'chip-text' }, x))), toggle)
      : h('span', { class: 'muted' }, 'None'));
}

export function policyRow(policies, hideEmpty = false) {
  const list = Array.isArray(policies) ? policies.map(String).filter(Boolean) : [];
  if (!list.length && hideEmpty) return null;
  return h('div', { class: 'pv-row' }, h('div', { class: 'pv-lbl' }, 'Policies', list.length ? h('span', { class: 'n' }, String(list.length)) : null),
    list.length ? h('ul', { class: 'pv-policies' }, list.map((p) => h('li', null, p))) : h('span', { class: 'muted' }, 'None'));
}

// The CLI flags as one flag (with its value) per line.
export function flagText(flags) {
  if (typeof flags === 'string') return flags.trim();
  if (!Array.isArray(flags)) return '';
  const quote = (x) => (/[\s"]/.test(x) ? `"${x.replace(/"/g, '\\"')}"` : x);
  const lines = [];
  for (const raw of flags) {
    const f = String(raw);
    if (!lines.length || f.startsWith('-') || /^[A-Z][A-Z0-9_]*=/.test(f)) lines.push(f);
    else lines[lines.length - 1] += ` ${quote(f)}`;
  }
  return lines.join('\n');
}

export function previewFrom(addons) {
  const pv = { skills: [], agents: [], mcp_servers: [], host_tools: [], policies: [] };
  for (const ad of addons) {
    const c = ad.contents && typeof ad.contents === 'object' ? ad.contents : {};
    for (const k of Object.keys(pv)) if (Array.isArray(c[k])) pv[k].push(...c[k].map(String));
  }
  for (const k of Object.keys(pv)) pv[k] = [...new Set(pv[k])];
  return pv;
}

export function previewCard(pv, computed) {
  const note = computed ? 'From the add-ons you picked. Create the agent to see the exact CLI flags.'
    : ap.dirty ? 'You have unsaved changes. Save to update this.'
      : `${personal().product} turns the profile into these at every run. Nothing goes into your CLI’s own settings.`;

  const card = h('section', { class: 'card panel ae-preview', 'aria-label': 'What each run gets' },
    h('div', { class: 'panel-head' }, icon('layers'), h('h2', null, 'What each run gets')),
    h('p', { class: `hint${ap.dirty && !computed ? ' hint-warn' : ''}` }, note));
  if (pv.error) card.appendChild(callout('danger', 'alert', `${personal().product} couldn’t build the preview: ${pv.error}`));
  const conflicts = (Array.isArray(pv.conflicts) ? pv.conflicts : []).filter(Boolean).map(String);
  if (conflicts.length) {
    card.appendChild(h('div', { class: 'pv-conflicts', role: 'note' },
      icon('alert', 'ico-sm'),
      h('div', null, h('strong', null, 'Heads-up'), h('ul', null, conflicts.map((c) => h('li', null, c))))));
  }

  const rows = [
    listRow('Skills', pv.skills, { key: 'pv:skills', limit: 14 }),
    listRow('Sub-agents', pv.agents, { key: 'pv:agents', limit: 10 }),
    listRow('MCP servers', pv.mcp_servers, { key: 'pv:mcp', mono: true }),
    listRow('Disabled MCP servers', pv.disabled_mcp_servers, { key: 'pv:mcp-off', mono: true, hideEmpty: true }),
    listRow('Compatibility tools', pv.host_tools, { key: 'pv:host-tools', mono: true, hideEmpty: true }),
    listRow('Allowed extra directories (--add-dir)', pv.allowed_dirs, { key: 'pv:dirs', mono: true }), // copy-lint: technical
    policyRow(pv.policies)].filter((child) => child !== null);
  const agency = pv.loaded_by_agency;
  if (Array.isArray(agency) && agency.length) rows.push(listRow('Loaded by Agency itself', agency, { key: 'pv:agency', hideEmpty: true }));
  const notes = (Array.isArray(pv.notes) ? pv.notes : []).filter(Boolean).map(String);
  if (notes.length) {
    rows.push(h('div', { class: 'pv-row' }, h('div', { class: 'pv-lbl' }, 'When a conversation resumes'),
      h('ul', { class: 'muted' }, notes.map((n) => h('li', null, n)))));
  }
  if (!computed) {
    const text = flagText(pv.flags);
    rows.push(h('div', { class: 'pv-row' }, h('div', { class: 'pv-lbl' }, 'CLI flags'),
      text ? h('div', { class: 'pre pv-flags' }, text.split('\n').map((line) => h('div', { class: 'fl' }, line))) : h('span', { class: 'muted' }, 'None')));
    const profile = typeof pv.profile === 'string' ? pv.profile : pv.profile?.path;
    if (profile) rows.push(h('p', { class: 'hint pv-profile', title: profile }, 'Profile folder: ', h('span', { class: 'mono' }, profile)));
  }
  card.appendChild(technicalDetails('Technical details', rows));
  return card;
}

export function renderAgentPreview(isNew) {
  const box = $('#ae-preview');
  if (!box) return;
  let pv;
  if (isNew) {
    const f = $('#ae-form form');
    pv = previewFrom((f ? $$('input[name="addons"]:checked', f).map((i) => i.value) : []).map(addonById).filter(Boolean));
    pv.allowed_dirs = directoryLines(f?.elements.namedItem('allowed_dirs')?.value || '');
  } else pv = ap.detail?.preview || {};
  if (!setSig(box, sigOf(isNew, pv, ap.dirty, [...ui.listOpen].filter((k) => k.startsWith('pv:'))))) return;
  box.replaceChildren(previewCard(pv, isNew));
}

export function missionRow(t) {
  if (t.run_id) {
    return h('li', { class: 'mini-item', 'data-reviewed-run': t.run_id },
      h('a', { class: 'mini-row', href: reviewedRunLink(t), title: t.title },
        h('span', { class: 'grow' }, h('strong', null, t.title || 'Untitled mission'),
          h('small', { class: 'muted', style: 'display:block' }, `Lead: ${reviewedLead(t)} · ${reviewedStage(t)}`)),
        h('span', { class: 'badge', 'data-board-status': boardStatus(t) }, WORK_COLS.find((c) => c.id === boardStatus(t))?.title)));
  }
  const code = t.code || `T-${t.id}`;
  return h('li', { class: 'mini-item' },
    h('button', { type: 'button', class: 'mini-row', onclick: () => openTask(t.id), title: t.title || code },
      h('span', { class: 'tchip-code' }, code),
      h('span', { class: 'mr-title' }, t.title || firstLine(t.brief) || 'Untitled mission'),
      statusPill(taskStatusKind(t))),
    isQueued(t) ? h('button', { type: 'button', class: 'btn btn-xs btn-ghost mini-edit', title: `Edit ${code} before an agent takes it`, 'aria-label': `Edit ${code}`, onclick: () => openEditMission(t.id) }, icon('edit', 'ico-xs'), 'Edit') : null);
}

export function convoRow(s) {
  return h('li', null, h('a', { class: 'mini-row', href: `#/session/${enc(s.id)}`, title: sessionTitle(s) },
    h('span', { class: 'mr-title' }, sessionTitle(s) || 'Conversation'),
    timeEl(s.activity_at || s.updated_at, 'mr-time'),
    stateBadge(s)));
}

export function renderAgentActivity(isNew) {
  const box = $('#ae-activity');
  if (!box) return;
  if (isNew) { if (setSig(box, 'new')) box.replaceChildren(); return; }
  const when = (x) => toMs(x.activity_at || x.updated_at) || 0;
  const missions = (ap.detail?.missions || []).slice().sort((a, b) => when(b) - when(a));
  const sessions = (ap.detail?.sessions || []).slice().sort((a, b) => when(b) - when(a));
  const mOpen = ui.listOpen.has('ae:missions');
  const cOpen = ui.listOpen.has('ae:convos');
  const sig = sigOf(missions.map((t) => [t.id, t.code, t.title, t.status, t.ready, t.owner_session]), sessions.map((s) => [s.id, s.name, s.state, s.activity_at, s.draining, s.quarantine_reason]), (desk().sessions || []).map((s) => [s.id, s.draining, s.quarantine_reason]), mOpen, cOpen, assistantSessionId(), desk().standing_queues);
  if (!setSig(box, sig)) return;
  const LIMIT = 6;
  const more = (key, list, open) => (list.length > LIMIT ? h('button', {
    type: 'button', class: 'linkish pv-more', onclick: () => { if (open) ui.listOpen.delete(key); else ui.listOpen.add(key); render(); },
  }, open ? 'Show fewer' : `Show all ${list.length}`) : null);
  box.replaceChildren(...[renderAgentQueues(ap.detail.agent)].filter(Boolean), h('section', { class: 'card panel ae-activity', 'aria-label': 'Missions and conversations' },
    h('div', { class: 'panel-head' }, icon('task'), h('h2', null, 'Missions'), h('span', { class: 'count-pill' }, missions.length ? String(missions.length) : null)),
    missions.length ? h('ul', { class: 'mini-rows' }, (mOpen ? missions : missions.slice(0, LIMIT)).map(missionRow)) : h('p', { class: 'muted' }, 'No missions yet.'),
    more('ae:missions', missions, mOpen),
    h('div', { class: 'panel-head sub' }, icon('message'), h('h2', null, 'Conversations'), h('span', { class: 'count-pill' }, sessions.length ? String(sessions.length) : null)),
    sessions.length ? h('ul', { class: 'mini-rows' }, (cOpen ? sessions : sessions.slice(0, LIMIT)).map(convoRow)) : h('p', { class: 'muted' }, 'No conversations yet.'),
    more('ae:convos', sessions, cOpen)));
}

export function setupAgentsPage() {
  $('#ag-archived').addEventListener('change', (e) => { ui.showArchived = e.currentTarget.checked; render(); });
}

// ---------- add-ons (#/addons) ----------

export const adState = { addons: null, available: null, error: null, loading: false, seq: 0, tab: 'folder' };
export const AD_TABS = ['folder', 'git', 'mcp', 'agency', 'marketplace'];

export async function loadAddons() {
  if (store.authFailed || !isSignedIn()) return;
  const seq = ++adState.seq;
  adState.loading = true;
  renderAvailable();
  try {
    const res = await api('GET', '/api/addons');
    if (seq !== adState.seq) return;
    adState.addons = Array.isArray(res.addons) ? res.addons : null;
    adState.available = Array.isArray(res.available) ? res.available : [];
    adState.error = null;
  } catch (err) {
    if (seq !== adState.seq) return;
    adState.error = err;
  } finally {
    if (seq === adState.seq) {
      adState.loading = false;
      renderAvailable();
      if (route.view === 'addons' && store.desk) renderAddonsPage();
    }
  }
}

export function sourceText(ad) {
  const src = ad.source && typeof ad.source === 'object' ? ad.source : {};
  const mono = (x) => h('span', { class: 'mono' }, x);
  switch (src.from) {
    case 'agency': return ['Imported from Agency', src.name && src.name !== ad.name ? [' (', mono(src.name), ')'] : null];
    case 'folder': return ['From the folder ', mono(src.path || '')];
    case 'git': return ['From git ', mono(src.url || '')];
    case 'mcp': return 'An MCP server you described';
    case 'builtin': return `Comes with ${personal().product}`;

    default: return src.from ? `From ${src.from}` : '';
  }
}

export function serverRow(c) {
  const definitions = c.servers && typeof c.servers === 'object' && !Array.isArray(c.servers) ? c.servers : {};
  const names = [...new Set([...(c.mcp_servers || []), ...Object.keys(definitions)])];
  if (!Object.keys(definitions).length) return listRow('MCP servers', names, { mono: true, hideEmpty: true });
  const servers = names.map((name) => [name, definitions[name]]);
  return h('div', { class: 'pv-row' },
    h('div', { class: 'pv-lbl' }, servers.length === 1 ? 'MCP server' : 'MCP servers', servers.length > 1 ? h('span', { class: 'n' }, String(servers.length)) : null),
    h('div', { class: 'ad-servers' }, servers.map(([name, def]) => {
      const d = def && typeof def === 'object' ? def : {};
      const target = d.url || [d.command, ...(Array.isArray(d.args) ? d.args : [])].filter(Boolean).join(' ');
      // Values of env vars and headers can be secrets: only their names are shown.
      const keys = Object.keys((d.url ? d.headers : d.env) || {});
      return h('div', { class: 'ad-server' },
        h('span', { class: 'chip chip-mono' }, name),
        target ? h('code', { class: 'ad-cmd', title: target }, target)
          : h('span', { class: 'muted' }, (c.native_mcp_servers || []).includes(name) ? 'Native plugin server' : '(not set)'),
        keys.length ? h('span', { class: 'muted' }, `${d.url ? 'headers' : 'env'}: ${keys.join(', ')}`) : null);
    })));
}

export function addonAction(btn, ad, body, ok) {
  return act(btn, () => api('POST', `/api/addons/${enc(ad.id)}/action`, body), ok).then((res) => {
    if (res && !Array.isArray(desk().addons)) loadAddons();
    return res;
  });
}

export function usedBy(ad) {
  const ids = Array.isArray(ad.agents) ? ad.agents : [];
  const chips = ids.map((id) => {
    const agent = agentById(id);
    const name = agent?.name || id;
    const detach = h('button', { type: 'button', class: 'chip-x', 'aria-label': `Detach from ${name}`, title: `Detach from ${name}` }, icon('x'));
    detach.addEventListener('click', () => addonAction(detach, ad, { action: 'detach', agent: id }, `${ad.name} detached from ${name}`));
    return h('span', { class: `chip chip-agent chip-removable${agent?.archived ? ' archived' : ''}`, title: agent?.archived ? `${name} (archived)` : null },
      icon('bot', 'ico-xs'), h('a', { class: 'chip-text', href: `#/agents/${enc(id)}` }, name), detach);
  });
  const options = agentList().filter((a) => !a.archived && !ids.includes(a.id)).sort(byName);
  let attach = null;
  if (options.length) {
    const sel = h('select', { class: 'sel-sm', 'aria-label': `Attach ${ad.name} to an agent` },
      h('option', { value: '' }, 'Attach to…'), options.map((a) => h('option', { value: a.id }, a.name)));
    const btn = h('button', { type: 'button', class: 'btn btn-sm' }, 'Attach');
    btn.addEventListener('click', () => {
      const id = sel.value;
      if (!id) { sel.focus(); toast('Pick the agent to attach it to.', 'error'); return; }
      const name = options.find((a) => a.id === id)?.name || id;
      addonAction(btn, ad, { action: 'attach', agent: id }, `${ad.name} attached to ${name}`);
    });
    attach = h('div', { class: 'ad-attach' }, sel, btn);
  }
  return h('div', { class: 'ad-used' },
    h('div', { class: 'pv-lbl' }, 'Used by'),
    h('div', { class: 'ad-used-row' }, chips.length ? chips : h('span', { class: 'muted' }, 'No agents yet'), attach));
}

export function addonCard(ad) {
  const c = ad.contents && typeof ad.contents === 'object' ? ad.contents : {};
  const kind = ad.kind || 'plugin';
  const from = ad.source?.from;
  const key = (k) => `ad:${ad.id}:${k}`;
  const actions = [];
  if (!ad.builtin && ['agency', 'folder', 'git'].includes(from)) {
    const upd = h('button', { type: 'button', class: 'btn btn-sm', title: 'Copy the newest version from where it came from' }, icon('resume'), 'Update');
    upd.addEventListener('click', () => addonAction(upd, ad, { action: 'update' }, (r) => (r.addon?.version ? `${ad.name} is at ${ver(r.addon.version)}` : `${ad.name} updated`)));
    actions.push(upd);
  }
  if (!ad.builtin) {
    actions.push(confirmBtn({
      key: `rm:${ad.id}`, cls: 'btn btn-sm btn-danger', label: 'Remove', armedLabel: 'Confirm remove', iconName: 'trash',
      title: 'Remove it from the library. It’s detached from its agents; runs already going keep it.',
      run: (b) => addonAction(b, ad, { action: 'remove' }, `${ad.name} removed`),
    }));
  }
  return h('article', { class: `card addon kind-${kind}`, 'aria-label': `${ad.name || ad.id} add-on` },
    h('div', { class: 'ad-head' },
      h('span', { class: `ad-ico kind-${kind}`, 'aria-hidden': 'true' }, icon(KIND_ICON[kind] || 'plug')),
      h('div', { class: 'grow' },
        h('div', { class: 'ad-title' }, h('h3', null, ad.name || ad.id), kindBadge(kind),
          ad.version ? h('span', { class: 'chip chip-outline chip-mono', title: 'Version' }, ver(ad.version)) : null,
          ad.builtin ? h('span', { class: 'badge badge-plain badge-info' }, 'Built in') : null),
        h('div', { class: 'ad-source', title: ad.path ? `In the library at ${ad.path}` : null }, sourceText(ad))),
      actions.length ? h('div', { class: 'ad-actions' }, actions) : null),
    c.description ? h('p', { class: 'ad-desc' }, c.description) : null,
    h('div', { class: 'ad-contents' },
      listRow('Skills', c.skills, { key: key('skills'), limit: 10, hideEmpty: true }),
      listRow('Sub-agents', c.agents, { key: key('agents'), limit: 10, hideEmpty: true }),
      listRow('Compatibility tools', c.host_tools, { key: key('host-tools'), mono: true, hideEmpty: true }),
      serverRow(c),
      c.hooks ? h('div', { class: 'pv-row pv-inline' }, h('div', { class: 'pv-lbl' }, 'Hooks'), h('span', null, 'Included')) : null,
      policyRow(c.policies, kind !== 'pack')),
    usedBy(ad));
}

export function renderAddonsPage() {
  const list = addonList().slice().sort((a, b) => (Number(!!b.builtin) - Number(!!a.builtin)) || byName(a, b));
  const agentsSig = agentList().map((a) => [a.id, a.name, a.archived]);
  const items = list.map((ad) => ({
    key: `ad:${ad.id}`,
    sig: sigOf(ad, agentsSig, [...ui.listOpen].filter((k) => k.startsWith(`ad:${ad.id}:`))),
    render: () => addonCard(ad),
  }));
  if (!items.length) {
    items.push({ key: 'empty', sig: 'e', render: () => emptyEl('plug', 'No add-ons yet.', 'Import from a folder or git, describe an MCP server, or import from Agency.',
      h('button', { type: 'button', class: 'btn btn-sm', onclick: () => openAddonDialog() }, icon('plus'), 'Add an add-on')) });
  }
  reconcile($('#addons-list'), items);
}

// The "Add an add-on" dialog: Folder, Git, MCP server, From Agency.

export function selectAddonTab(tab, focus) {
  if (!AD_TABS.includes(tab)) tab = 'folder';
  adState.tab = tab;
  for (const b of $$('#addon-tabs [role="tab"]')) {
    const on = b.dataset.tab === tab;
    b.setAttribute('aria-selected', String(on));
    b.tabIndex = on ? 0 : -1;
    if (on && focus) b.focus();
  }
  for (const t of AD_TABS) $(`#adp-${t}`).hidden = t !== tab;
}

export function openAddonDialog(tab = adState.tab) {
  if (store.authFailed || !isSignedIn()) return;
  selectAddonTab(tab);
  const dlg = $('#dlg-addon');
  if (!dlg.open) dlg.showModal();
  selectAddonTab(adState.tab, true);
  loadAddons();
  loadMarketplace();
}

export function availRow(p) {
  const newer = p.imported && p.imported_version && p.version && String(p.imported_version) !== String(p.version);
  let action;
  if (p.imported && !newer) {
    action = h('span', { class: 'av-done' }, icon('check', 'ico-sm'), 'Imported');
  } else {
    action = h('button', { type: 'button', class: newer ? 'btn btn-sm' : 'btn btn-primary btn-sm' }, icon('download'), newer ? `Update to ${ver(p.version)}` : 'Import');
    action.addEventListener('click', async () => {
      const res = await act(action, () => api('POST', '/api/addons', { from: 'agency', name: p.name }), (r) => `${r.addon?.name || p.name} imported`);
      if (res) loadAddons();
    });
  }
  return h('div', { class: 'av-row' },
    h('span', { class: `ad-ico sm kind-${p.kind || 'plugin'}`, 'aria-hidden': 'true' }, icon(KIND_ICON[p.kind] || 'plug')),
    h('div', { class: 'grow' },
      h('div', { class: 'av-name' }, h('b', null, p.name), p.version ? h('span', { class: 'chip chip-outline chip-mono' }, ver(p.version)) : null,
        p.installed_in_agency ? h('span', { class: 'badge badge-plain badge-done', title: 'Agency loads it in its own sessions' }, 'Installed in Agency') : null,
        newer ? h('span', { class: 'muted' }, `You have ${ver(p.imported_version)}`) : null),
      p.description ? h('div', { class: 'av-desc' }, p.description) : null,
      p.path ? h('div', { class: 'av-path', title: p.path }, p.path) : null),
    action);
}

export function renderAvailable() {
  const box = $('#avail-list');
  if (!box) return;
  if (!adState.available) {
    if (adState.error) box.replaceChildren(emptyEl('alert', 'Couldn’t list Agency’s plugins.', adState.error.message));
    else box.replaceChildren(loadingEl('Looking in Agency’s cache…'));
    return;
  }
  const list = adState.available.slice().sort((a, b) => (Number(!!a.imported) - Number(!!b.imported)) || byName(a, b));
  const items = list.map((p) => ({ key: `av:${p.name}`, sig: sigOf(p), render: () => availRow(p) }));
  if (!items.length) {
    items.push({ key: 'empty', sig: 'e', render: () => emptyEl('plug', 'No plugins in Agency’s cache.', 'Install some in Agency, or add a folder or a git repository instead.') });
  }
  reconcile(box, items);
}

// ---------- marketplace (#/addons, Marketplace tab) ----------
// The catalogue is local and embedded (packs/marketplace.json). Activating
// installs into the library only; it creates an agent or a workflow only
// when a name is entered, and attaches to no agent from here (attach from
// the add-on card once it is installed). Deactivating detaches and keeps
// the library; removing deletes it. Relay packs are not distributed yet.

export const mpState = { items: null, error: null, loading: false, seq: 0 };

export async function loadMarketplace() {
  if (store.authFailed || !isSignedIn()) return;
  const seq = ++mpState.seq;
  mpState.loading = true;
  renderMarketplace();
  try {
    const res = await api('GET', '/api/marketplace');
    if (seq !== mpState.seq) return;
    mpState.items = Array.isArray(res.items) ? res.items : null;
    mpState.error = null;
  } catch (err) {
    if (seq !== mpState.seq) return;
    mpState.error = err;
  } finally {
    if (seq === mpState.seq) {
      mpState.loading = false;
      renderMarketplace();
    }
  }
}

function mpRequires(item) {
  const r = item.requires && typeof item.requires === 'object' ? item.requires : {};
  const bits = [];
  if (r.permissions) bits.push(`Permissions: ${r.permissions}`);
  if (Array.isArray(r.host_tools) && r.host_tools.length) bits.push(`Host tools: ${r.host_tools.join(', ')}`);
  if (r.mcp_servers && typeof r.mcp_servers === 'object' && Object.keys(r.mcp_servers).length) bits.push(`MCP: ${Object.keys(r.mcp_servers).join(', ')}`);
  if (Array.isArray(r.allowed_urls) && r.allowed_urls.length) bits.push(`URLs: ${r.allowed_urls.join(', ')}`);
  if (Array.isArray(r.connections) && r.connections.length) bits.push(`Connections: ${r.connections.join(', ')}`);
  return bits.length ? h('div', { class: 'av-desc' }, bits.join(' \u00b7 ')) : null;
}

function marketplaceRow(item) {
  const active = item.status === 'active';
  const installed = active || item.status === 'inactive';
  const actions = [];
  const refresh = () => { loadMarketplace(); loadAddons(); };
  if (item.kind === 'relay-pack') {
    actions.push(h('span', { class: 'muted' }, 'Not yet supported'));
  } else {
    if (!active) {
      let nameInput = null;
      let body = {};
      if (item.kind === 'agent' || item.kind === 'workflow' || item.kind === 'task-template') {
        const label = item.kind === 'agent' ? 'Agent name (optional \u2014 creates one)' : 'Workflow name (optional \u2014 creates one)';
        nameInput = h('input', { class: 'sel-sm', type: 'text', placeholder: label, 'aria-label': label });
      }
      const btn = h('button', { type: 'button', class: 'btn btn-primary btn-sm' }, icon('download'), installed ? 'Re-activate' : 'Activate');
      btn.addEventListener('click', async () => {
        if (nameInput && nameInput.value.trim()) {
          body = item.kind === 'agent'
            ? { create_agent: { name: nameInput.value.trim() } }
            : { create_workflow: { name: nameInput.value.trim() } };
        }
        const res = await act(btn, () => api('POST', `/api/marketplace/${enc(item.id)}/activate`, body), `${item.name} activated`);
        if (res) refresh();
      });
      actions.push(nameInput, btn);
    } else {
      const de = h('button', { type: 'button', class: 'btn btn-sm' }, 'Deactivate');
      de.addEventListener('click', async () => {
        const res = await act(de, () => api('POST', `/api/marketplace/${enc(item.id)}/deactivate`, {}), `${item.name} deactivated`);
        if (res) refresh();
      });
      actions.push(de);
    }
    if (installed) {
      actions.push(confirmBtn({
        key: `mp-rm:${item.id}`, cls: 'btn btn-sm btn-danger', label: 'Remove', armedLabel: 'Confirm remove', iconName: 'trash',
        title: 'Remove it from the marketplace and the library. Built-ins and in-use add-ons are refused.',
        run: (b) => act(b, () => api('POST', `/api/marketplace/${enc(item.id)}/remove`, {}), `${item.name} removed`).then((res) => { if (res) refresh(); return res; }),
      }));
    }
  }
  return h('div', { class: 'av-row' },
    h('span', { class: `ad-ico sm kind-${item.kind || 'plugin'}`, 'aria-hidden': 'true' }, icon(KIND_ICON[item.kind] || 'plug')),
    h('div', { class: 'grow' },
      h('div', { class: 'av-name' }, h('b', null, item.name), kindBadge(item.kind),
        item.version ? h('span', { class: 'chip chip-outline chip-mono' }, ver(item.version)) : null,
        active ? h('span', { class: 'badge badge-plain badge-done' }, 'Active')
          : installed ? h('span', { class: 'badge badge-plain' }, 'Inactive') : null),
      item.description ? h('div', { class: 'av-desc' }, item.description) : null,
      mpRequires(item)),
    h('div', { class: 'ad-actions' }, actions));
}

export function renderMarketplace() {
  const box = $('#marketplace-list');
  if (!box) return;
  if (!mpState.items) {
    if (mpState.error) box.replaceChildren(emptyEl('alert', 'Couldn\u2019t list the marketplace.', mpState.error.message));
    else box.replaceChildren(loadingEl('Looking in the marketplace\u2026'));
    return;
  }
  const list = mpState.items.slice().sort((a, b) => (a.kind < b.kind ? -1 : a.kind > b.kind ? 1 : byName(a, b)));
  const items = list.map((item) => ({ key: `mp:${item.id}`, sig: sigOf(item), render: () => marketplaceRow(item) }));
  if (!items.length) {
    items.push({ key: 'empty', sig: 'e', render: () => emptyEl('plug', 'The marketplace is empty.', 'Nothing ships in the embedded catalogue.') });
  }
  reconcile(box, items);
}

export function parsePairs(text, sep) {
  const pairs = {};
  for (const raw of String(text || '').split(/\r?\n/)) {
    const line = raw.trim();
    if (!line) continue;
    const i = line.indexOf(sep);
    if (i <= 0) return { pairs, bad: line };
    pairs[line.slice(0, i).trim()] = line.slice(i + 1).trim();
  }
  return { pairs, bad: null };
}

export function syncMcpTransport() {
  const http = $('#adp-mcp input[name="transport"]:checked')?.value === 'http';
  $('#mcp-command').hidden = http;
  $('#mcp-http').hidden = !http;
}

export async function importAddon(f, body, label) {
  const res = await act(f.querySelector('[type="submit"]'), () => api('POST', '/api/addons', body), (r) => `${r.addon?.name || label} added to the library`);
  if (!res) return;
  f.reset();
  syncMcpTransport();
  $('#dlg-addon').close();
}

export function setupAddonDialog() {
  $('#btn-add-addon').addEventListener('click', () => openAddonDialog('folder'));
  const folderPath = $('#adp-folder input[name="path"]');
  if (folderPath) folderPath.placeholder = isWindows() ? 'C:\\src\\my-skills' : '/path/to/my-skills';
  const tabs = $('#addon-tabs');
  tabs.addEventListener('click', (e) => {
    const b = e.target.closest('[role="tab"]');
    if (b) selectAddonTab(b.dataset.tab, false);
  });
  tabs.addEventListener('keydown', (e) => {
    const i = AD_TABS.indexOf(adState.tab);
    let next = null;
    if (e.key === 'ArrowRight') next = AD_TABS[(i + 1) % AD_TABS.length];
    else if (e.key === 'ArrowLeft') next = AD_TABS[(i + AD_TABS.length - 1) % AD_TABS.length];
    else if (e.key === 'Home') next = AD_TABS[0];
    else if (e.key === 'End') next = AD_TABS[AD_TABS.length - 1];
    if (next) { e.preventDefault(); selectAddonTab(next, true); }
  });
  selectAddonTab('folder');

  $('#adp-folder').addEventListener('submit', (e) => {
    e.preventDefault();
    const f = e.currentTarget;
    const path = formValue(f, 'path');
    const name = formValue(f, 'name');
    if (!path) { f.elements.namedItem('path').focus(); toast('Enter the folder’s path.', 'error'); return; }
    importAddon(f, name ? { from: 'folder', path, name } : { from: 'folder', path }, name || basename(path));
  });

  $('#adp-git').addEventListener('submit', (e) => {
    e.preventDefault();
    const f = e.currentTarget;
    const url = formValue(f, 'url');
    const name = formValue(f, 'name');
    if (!url) { f.elements.namedItem('url').focus(); toast('Enter the repository’s URL.', 'error'); return; }
    importAddon(f, name ? { from: 'git', url, name } : { from: 'git', url }, name || basename(url).replace(/\.git$/, ''));
  });

  const mcp = $('#adp-mcp');
  mcp.addEventListener('change', (e) => { if (e.target.name === 'transport') syncMcpTransport(); });
  mcp.addEventListener('submit', (e) => {
    e.preventDefault();
    const f = e.currentTarget;
    const el = (n) => f.elements.namedItem(n);
    const name = formValue(f, 'name');
    if (!name) { el('name').focus(); toast('Give the MCP server a name.', 'error'); return; }
    let server;
    if (f.querySelector('input[name="transport"]:checked')?.value === 'http') {
      const url = formValue(f, 'url');
      if (!safeUrl(url)) { el('url').focus(); toast('Enter the server’s http or https URL.', 'error'); return; }
      const { pairs, bad } = parsePairs(el('headers').value, ':');
      if (bad) { el('headers').focus(); toast('Write each header as KEY: VALUE.', 'error', bad); return; }
      server = { type: 'http', url };
      if (Object.keys(pairs).length) server.headers = pairs;
    } else {
      const command = formValue(f, 'command');
      if (!command) { el('command').focus(); toast('Enter the command that starts the server.', 'error'); return; }
      const args = el('args').value.split(/\r?\n/).map((x) => x.trim()).filter(Boolean);
      const { pairs, bad } = parsePairs(el('env').value, '=');
      if (bad) { el('env').focus(); toast('Write each environment variable as KEY=VALUE.', 'error', bad); return; }
      server = { command };
      if (args.length) server.args = args;
      if (Object.keys(pairs).length) server.env = pairs;
    }
    importAddon(f, { from: 'mcp', name, server }, name);
  });
  syncMcpTransport();
}
