import { MOCK, activeProject, agentById, api, desk, enc, h, names, route, taskCode, technicalDetails, timeEl, truncate } from './core.js';
import { openTask } from './work.js';

// Deterministic workflow DAG (inline SVG, no drag-and-drop) and its read-only step inspector.
const NODE_W = 184;
const NODE_H = 84;
const GAP_X = 64;
const GAP_Y = 36;
const PAD_X = 20;
const PAD_TOP = 56;
const PAD_BOTTOM = 20;
const SVG_NS = 'http://www.w3.org/2000/svg';

function svg(tag, attrs, ...kids) {
  const el = document.createElementNS(SVG_NS, tag);
  for (const [key, value] of Object.entries(attrs || {})) if (value != null && value !== false) el.setAttribute(key, value === true ? '' : String(value));
  for (const kid of kids.flat()) if (kid != null && kid !== false) el.append(kid);
  return el;
}

// A parallel group is a real join node (the runner gives it a step row); its children are nodes too.
export function flattenSteps(steps) {
  return (steps || []).flatMap((s) => (s.kind === 'parallel' ? [s, ...flattenSteps(s.steps)] : [s]));
}

// Layers are longest paths over depends_on; order inside a layer is definition order, so the layout never moves.
export function layoutDag(definition) {
  const steps = flattenSteps(definition?.steps);
  const byKey = new Map(steps.map((s) => [s.key, s]));
  const depth = new Map();
  const visiting = new Set();
  const layerOf = (s) => {
    if (depth.has(s.key)) return depth.get(s.key);
    if (visiting.has(s.key)) return 0;
    visiting.add(s.key);
    const layer = Math.max(-1, ...(s.depends_on || []).filter((d) => byKey.has(d)).map((d) => layerOf(byKey.get(d)))) + 1;
    visiting.delete(s.key);
    depth.set(s.key, layer);
    return layer;
  };
  const rows = new Map();
  const nodes = steps.map((s) => {
    const layer = layerOf(s);
    const row = rows.get(layer) || 0;
    rows.set(layer, row + 1);
    return { step: s, key: s.key, layer, row, x: PAD_X + layer * (NODE_W + GAP_X), y: PAD_TOP + row * (NODE_H + GAP_Y) };
  });
  const at = new Map(nodes.map((n) => [n.key, n]));
  const edges = [];
  for (const n of nodes) {
    for (const dep of n.step.depends_on || []) {
      const from = at.get(dep);
      if (!from) continue;
      const routed = [...Object.entries(from.step.routes || {}).filter(([, t]) => t.includes(n.key)).map(([label]) => label),
        ...((from.step.default_route || []).includes(n.key) ? ['default'] : [])];
      edges.push({ from, to: n, type: routed.length ? 'route' : 'dep', label: routed.join(', ') });
    }
    if (n.step.kind === 'gate') {
      // A gate's send-back targets are its gate_policy route_back_to when
      // one is declared; send_back_targets is the deprecated alias.
      const targets = n.step.gate_policy?.route_back_to ?? n.step.send_back_targets ?? [];
      for (const target of targets) if (at.has(target)) edges.push({ from: n, to: at.get(target), type: 'send-back', label: 'send back' });
    }
  }
  const layers = Math.max(0, ...nodes.map((n) => n.layer)) + 1;
  const maxRows = Math.max(1, ...rows.values());
  return { nodes, edges, width: PAD_X * 2 + layers * NODE_W + (layers - 1) * GAP_X, height: PAD_TOP + maxRows * NODE_H + (maxRows - 1) * GAP_Y + PAD_BOTTOM };
}

// The store's current_steps uses the most recently inserted step row (id), not
// the retry count: feedback creates a new generation with attempt 1.
export const attemptOrder = (a, b) => (Number(a.id) - Number(b.id)) || (a.generation || 1) - (b.generation || 1) || a.attempt - b.attempt;
export const attemptsOf = (run, key) => (run?.steps || []).filter((s) => s.step_key === key).sort(attemptOrder);
export const latestAttempt = (run, key) => attemptsOf(run, key).at(-1) || null;
export const attemptLabel = (a) => `${a.generation != null ? `Revision ${a.generation} · ` : ''}Attempt ${a.attempt}`;
const statusOf = (run, step) => (run ? latestAttempt(run, step.key)?.status || 'not started' : 'not run');

// A gate's own status word is "gate"; shown as a status it would repeat its kind, so it reads as what it means.
export const statusLabel = (status) => (status === 'gate' ? 'waiting for you' : String(status).replace(/_/g, ' '));
export const KIND_LABEL = { mission: 'Mission', task: 'Task', script: 'Script', gate: 'Gate', parallel: 'Parallel group' };
export const kindLabel = (kind) => KIND_LABEL[kind] || String(kind);
// Who does the step: the agent for a mission, the role for a task (the
// agent binds by name when the run starts), the operator for a gate.
export function stepWho(step) {
  if (step.kind === 'mission') return agentById(step.agent)?.name || step.agent || 'no agent';
  if (step.kind === 'task') return step.role ? `role ${step.role}` : 'no role';
  if (step.kind === 'gate') return names().operator;
  if (step.kind === 'parallel') return `${(step.steps || []).length} step${(step.steps || []).length === 1 ? '' : 's'}`;
  return 'this computer';
}

function edgePath(e) {
  if (e.type === 'send-back') {
    const sx = e.from.x + NODE_W / 2;
    const tx = e.to.x + NODE_W / 2;
    const sy = e.from.y;
    const ty = e.to.y;
    const lift = 34 + Math.abs(e.from.row - e.to.row) * 6;
    return `M ${sx} ${sy} C ${sx} ${Math.min(sy, ty) - lift}, ${tx} ${Math.min(sy, ty) - lift}, ${tx} ${ty}`;
  }
  const x1 = e.from.x + NODE_W;
  const y1 = e.from.y + NODE_H / 2;
  const x2 = e.to.x;
  const y2 = e.to.y + NODE_H / 2;
  const mid = (x1 + x2) / 2;
  return `M ${x1} ${y1} C ${mid} ${y1}, ${mid} ${y2}, ${x2} ${y2}`;
}

// The server numbers each run of a workflow; a list of recent runs could not give a stable number.
export function runNumber(run) {
  return Number.isInteger(run.run_number) ? run.run_number : null;
}

export function stepsTable(run) {
  const steps = flattenSteps(run.definition?.steps);
  return h('table', { class: 'run-table steps-table' }, h('thead', null, h('tr', null,
    ['Step', 'Kind', 'Status', 'Attempt', 'Mission'].map((c) => h('th', { scope: 'col' }, c)))),
  h('tbody', null, steps.map((s) => {
    const a = latestAttempt(run, s.key);
    return h('tr', { 'data-step-key': s.key }, h('th', { scope: 'row' }, s.key), h('td', null, kindLabel(s.kind)),
      h('td', null, statusLabel(a?.status || 'not started')), h('td', null, a ? a.generation > 1 ? attemptLabel(a) : String(a.attempt) : '—'),
      h('td', null, a?.task_id != null ? h('button', { type: 'button', class: 'linkish', onclick: () => openTask(a.task_id) }, a.mission_code || taskCode(a.task_id)) : '—'));
  })));
}

// A node is a button: selection only moves the inspector, it never approves, retries or runs anything.
let dagSeq = 0;
export function workflowDag(definition, run, { selected = null, onSelect = () => {} } = {}) {
  const layout = layoutDag(definition);
  const arrowId = `dag-arrow-${++dagSeq}`;
  if (!layout.nodes.length) return h('p', { class: 'hint' }, 'This workflow has no steps.');
  const order = layout.nodes;
  const tabbable = order.some((n) => n.key === selected) ? selected : order[0].key;
  const nodeEls = order.map((n) => {
    const status = statusLabel(statusOf(run, n.step));
    const attempt = latestAttempt(run, n.key);
    const model = n.step.kind === 'mission' || n.step.kind === 'task' ? n.step.model : null;
    const who = `${kindLabel(n.step.kind)} · ${stepWho(n.step)}`;
    const label = `${n.key}, ${who}, ${status}${attempt ? `, ${attempt.generation > 1 ? attemptLabel(attempt) : 'attempt ' + attempt.attempt}` : ''}${model ? `, model ${model}` : ''}`;
    const el = svg('g', { class: `dag-node st-${String(statusOf(run, n.step)).replace(/\s+/g, '-')}${selected === n.key ? ' selected' : ''}`, role: 'button',
      tabindex: n.key === tabbable ? '0' : '-1', 'aria-pressed': String(selected === n.key), 'aria-label': label, 'data-step-key': n.key,
      transform: `translate(${n.x} ${n.y})` },
    svg('title', null, label),
    svg('rect', { class: 'dag-box', width: NODE_W, height: NODE_H, rx: 8 }),
    svg('text', { class: 'dag-key', x: 12, y: 24 }, truncate(n.key, 22)),
    svg('text', { class: 'dag-kind', x: 12, y: 44 }, truncate(who, 26)),
    svg('text', { class: 'dag-status', x: 12, y: 64 }, status),
    attempt ? svg('text', { class: 'dag-attempt', x: NODE_W - 12, y: 24, 'text-anchor': 'end' },
      attempt.generation > 1 ? `rev ${attempt.generation} · #${attempt.attempt}` : `attempt ${attempt.attempt}`) : null,
    model ? svg('text', { class: 'dag-pill', x: NODE_W - 12, y: 64, 'text-anchor': 'end' }, truncate(model, 18)) : null);
    return el;
  });
  const edgeEls = layout.edges.map((e) => svg('g', { class: 'dag-edge-group' },
    svg('path', { class: `dag-edge ${e.type}`, d: edgePath(e), fill: 'none', 'marker-end': `url(#${arrowId})` }),
    e.type !== 'dep' ? svg('text', { class: 'dag-edge-label', x: e.type === 'send-back' ? (e.from.x + e.to.x + NODE_W) / 2 : (e.from.x + NODE_W + e.to.x) / 2,
      y: e.type === 'send-back' ? Math.min(e.from.y, e.to.y) - 40 : (e.from.y + e.to.y + NODE_H) / 2 - 6, 'text-anchor': 'middle' }, e.label) : null));
  const root = svg('svg', { class: 'dag', width: layout.width, height: layout.height, viewBox: `0 0 ${layout.width} ${layout.height}`,
    role: 'group', 'aria-label': 'Workflow graph. Use arrow keys to move between steps, Enter to inspect a step.' },
  svg('defs', null, svg('marker', { id: arrowId, viewBox: '0 0 10 10', refX: 9, refY: 5, markerWidth: 7, markerHeight: 7, orient: 'auto-start-reverse' },
    svg('path', { d: 'M 0 0 L 10 5 L 0 10 z', class: 'dag-arrowhead' }))),
  edgeEls, nodeEls);
  const focusAt = (i) => {
    const el = nodeEls[(i + nodeEls.length) % nodeEls.length];
    for (const other of nodeEls) other.setAttribute('tabindex', other === el ? '0' : '-1');
    el.focus();
  };
  const move = (from, dir) => {
    const here = layout.nodes[from];
    const pick = (cands) => cands.sort((a, b) => Math.abs(a.row - here.row) - Math.abs(b.row - here.row) || a.row - b.row)[0];
    if (dir === 'right') return pick(layout.nodes.filter((n) => n.layer > here.layer && n.layer === Math.min(...layout.nodes.filter((m) => m.layer > here.layer).map((m) => m.layer))));
    if (dir === 'left') return pick(layout.nodes.filter((n) => n.layer < here.layer && n.layer === Math.max(...layout.nodes.filter((m) => m.layer < here.layer).map((m) => m.layer))));
    const column = layout.nodes.filter((n) => n.layer === here.layer);
    return column[column.indexOf(here) + (dir === 'down' ? 1 : -1)];
  };
  root.addEventListener('click', (e) => { const g = e.target.closest('.dag-node'); if (g) onSelect(g.dataset.stepKey); });
  root.addEventListener('keydown', (e) => {
    const g = e.target.closest?.('.dag-node');
    if (!g) return;
    const i = nodeEls.indexOf(g);
    if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); onSelect(g.dataset.stepKey); return; }
    const dir = { ArrowRight: 'right', ArrowLeft: 'left', ArrowDown: 'down', ArrowUp: 'up' }[e.key];
    if (dir) {
      e.preventDefault();
      const next = move(i, dir);
      if (next) focusAt(layout.nodes.indexOf(next));
    } else if (e.key === 'Home') { e.preventDefault(); focusAt(0); }
    else if (e.key === 'End') { e.preventDefault(); focusAt(nodeEls.length - 1); }
  });
  return h('div', { class: 'dag-scroll', role: 'region', 'aria-label': 'Workflow graph', tabindex: '0' }, root);
}

// ---------- inspector ----------

const previews = new Map();
const definitionSelection = new Map();
let liveSelection = null;
let version = 0;

const ownerOf = (run) => run.id != null ? run.id : `def:${run.workflow_id}`;
const dropPreviews = (owner) => { for (const [id, entry] of previews) if (entry.owner === owner) previews.delete(id); };

export const selectedStep = (owner) => owner.startsWith('def:') ? definitionSelection.get(owner) : liveSelection?.owner === owner ? liveSelection.key : null;
// A changed selection forgets that owner's previews, so returning to a step asks again instead of reusing a late reply.
export function selectStep(owner, key) {
  if (selectedStep(owner) === key) return;
  dropPreviews(owner);
  if (owner.startsWith('def:')) definitionSelection.set(owner, key);
  else {
    if (liveSelection) dropPreviews(liveSelection.owner);
    liveSelection = key == null ? null : { owner, key };
  }
  version += 1;
}
// Bumped whenever an on-demand response lands, so surfaces that cache by signature repaint.
export const inspectorVersion = () => version;

// Called when a surface is left (navigation, inspector tab or collapse, project scope): every pending reply becomes stale.
export function resetStepInspector() { if (previews.size) { previews.clear(); version += 1; } }

// Previews belong to the surface, project scope, owner and revision they were requested for.
const surfaceOf = (surface) => JSON.stringify([surface, route.view, route.id ?? null, activeProject()]);
const previewKey = (run, key, surface) => JSON.stringify([surfaceOf(surface), ownerOf(run), run.workflow_id, run.definition_revision, run.workspace_id ?? null, key]);

async function loadPreview(run, key, rerender, surface) {
  const id = previewKey(run, key, surface);
  if (previews.has(id)) return;
  const pending = { state: 'loading', owner: ownerOf(run) };
  previews.set(id, pending);
  const body = { step_key: key };
  if (run.id != null && run.workspace_id != null) body.project_id = run.workspace_id;
  let entry;
  try { entry = { state: 'ready', owner: pending.owner, preview: (await api('POST', `/api/workflows/${enc(run.workflow_id)}/preview-step`, body)).preview }; }
  catch (err) { entry = { state: 'error', owner: pending.owner, message: err.message }; }
  if (previews.get(id) !== pending) return;
  // The view that asked is gone (another route, run or project scope): the reply is not kept for a later view.
  if (previewKey(run, key, surface) !== id) { previews.delete(id); return; }
  previews.set(id, entry);
  version += 1;
  rerender();
}

const fact = (label, value) => h('li', null, `${label}: `, h('strong', null, String(value)));

// Only fields the backend recorded are shown; token counts appear only when a run emitted them.
function telemetryBlock(t) {
  if (!t) return h('p', { class: 'hint' }, 'Native details unavailable: no telemetry recorded for this step yet.');
  const tech = [];
  const items = [fact('Attempt', t.attempt), fact('Reworks', t.reworks)];
  if (t.elapsed_ms != null) items.push(fact('Elapsed', `${(t.elapsed_ms / 1000).toFixed(1)} s`));
  if (t.tool_calls_recorded != null) {
    items.push(t.tool_calls_recorded > 0 ? fact('Tool calls recorded', t.tool_calls_recorded)
      : fact('Tool calls', 'Unavailable (no tool events recorded)'));
    if (t.tool_calls_unidentified > 0) tech.push(fact('Of which without a tool ID', `${t.tool_calls_unidentified} (each counted once, not merged)`));
  } else items.push(fact('Tool calls', 'Unavailable (not recorded)'));
  if (t.agent_runs != null) {
    tech.push(fact('Activated native runs', t.agent_runs));
    for (const launch of t.native_launches || []) {
      const status = launch.activation_recorded ? 'activated' : 'no activation recorded';
      tech.push(fact(`Native run ${launch.run_id}`, `${status}; Krino conversation: ${launch.session_id || 'not recorded'}; launch model: ${launch.resolved_model || 'no selection recorded'}; CLI-reported: ${(launch.reported_models || []).join(' → ') || 'not recorded'}`));
    }
    const unrecorded = t.runs_without_model > 0 ? ` (${t.runs_without_model} of ${t.agent_runs} runs did not record a model)` : '';
    if (t.model) items.push(fact('CLI-reported model', t.model));
    else if (t.models?.length) items.push(fact('CLI-reported models', `${t.models.join(', ')}${unrecorded}`));
    else items.push(fact('CLI-reported model', 'unavailable (not recorded)'));
  }
  for (const [name, value] of Object.entries(t.tokens || {})) items.push(fact(name, value));
  const partial = t.tokens && t.agent_runs != null && t.usage_runs != null && t.usage_runs < t.agent_runs;
  return h('div', null, h('ul', { class: 'step-facts' }, items),
    tech.length ? h('ul', { class: 'step-facts' }, tech) : null,
    partial ? h('p', { class: 'hint' }, `Only ${t.usage_runs} of ${t.agent_runs} runs reported token counts, so these are partial.`) : null);
}

// Base is the agent the step names; the overlay is its stance and extra add-ons, both from the definition shown.
function previewBlock(entry, step, run) {
  const overlay = h('p', null, 'Base agent: ', h('strong', null, step.agent || 'none'), ' · Overlay: stance ',
    h('strong', null, step.stance || 'none'), ', add-ons ', h('strong', null, (step.extra_addons || []).join(', ') || 'none'));
  if (MOCK) return h('div', null, overlay, h('p', { class: 'hint' }, 'The offline demo shows the saved step settings. Full previews require a running desk.'));
  if (!entry || entry.state === 'loading') return h('div', null, overlay, h('p', { class: 'hint' }, 'Loading definition preview…'));
  if (entry.state === 'error') return h('div', null, overlay, h('p', { class: 'hint hint-warn', role: 'alert' }, `Preview unavailable: ${entry.message}`));
  const p = entry.preview || {};
  const rows = (p.sections || []).map((name) => [name, p[name]]).concat(['resolved_model', 'permissions', 'tool'].filter((k) => p[k] != null).map((k) => [k, p[k]]));
  const drift = run.id != null && p.workflow_revision != null && p.workflow_revision !== run.definition_revision;
  return h('div', null, overlay,
    h('p', { class: drift ? 'hint hint-warn' : 'hint', role: drift ? 'alert' : null },
      drift ? `This preview was composed from the workflow’s current revision ${p.workflow_revision}; this run executed revision ${run.definition_revision}, so what ran may differ.`
        : `Composed from workflow revision ${p.workflow_revision ?? run.definition_revision}.`),
    h('p', { class: 'hint' }, p.project_id != null ? `Composed for this run’s project (id ${p.project_id}), including its approved directories.`
      : 'No project selected: composed from the agent and overlays only, without project directories.'),
    h('dl', { class: 'step-preview' }, rows.flatMap(([name, value]) => [h('dt', null, name.replace(/_/g, ' ')),
      h('dd', { class: 'mono' }, Array.isArray(value) ? (value.length ? value.map(String).join(', ') : 'none') : String(value ?? 'none'))])));
}

const CAPTURE_CAP = 64 * 1024;
const DISPLAY_CAP = 8000;
const byteLength = (s) => new TextEncoder().encode(s).length;

function outputBlock(label, text) {
  if (typeof text !== 'string' || !text) return h('p', { class: 'hint' }, `${label}: nothing captured.`);
  const bytes = byteLength(text);
  return h('div', null, h('h4', null, label),
    h('p', { class: 'hint' }, `${bytes} bytes stored${bytes >= CAPTURE_CAP ? '; the 64 KiB capture limit was reached, so any further output was not stored' : ''}`
      + `${text.length > DISPLAY_CAP ? `; showing the first ${DISPLAY_CAP} characters` : ''}.`),
    h('pre', { class: 'pre step-output' }, text.slice(0, DISPLAY_CAP)));
}

function resultBlock(output) {
  if (output == null) return h('p', { class: 'hint' }, 'Structured result: none recorded.');
  const text = typeof output === 'string' ? output : JSON.stringify(output, null, 2);
  return h('div', null, h('h4', null, 'Structured result'),
    text.length > DISPLAY_CAP ? h('p', { class: 'hint' }, `Showing the first ${DISPLAY_CAP} of ${text.length} characters.`) : null,
    h('pre', { class: 'pre step-output' }, text.slice(0, DISPLAY_CAP)));
}

// Stdout, stderr and the structured result stay separate; cleanup is only claimed where it is known.
export function receiptView(step) {
  const r = step.script_receipt;
  const errorOnly = r && r.exit_code === undefined && r.stdout === undefined && typeof r.error === 'string';
  let cleanup;
  if (step.status === 'waiting_for_cleanup') cleanup = `${names().product} has not confirmed that the script’s process tree has stopped: the cleanup check failed or timed out. Whether the script is still running is not confirmed, and output below may be incomplete.`;
  else if (step.status === 'cancelling') cleanup = 'A stop was requested; cleanup has not been confirmed.';
  else if (errorOnly) cleanup = 'Only an error was stored; no output, exit code or cleanup confirmation was captured.';
  else if (r) cleanup = 'Process-tree cleanup was confirmed before this record was stored.';
  else cleanup = 'No record was stored, so cleanup and any output are unknown.';
  return h('div', { class: 'step-receipt' },
    h('p', null, 'Script state: ', h('strong', null, step.status)),
    h('p', { class: 'hint' }, cleanup),
    errorOnly ? h('p', { class: 'hint hint-warn' }, 'Stored error: ', h('span', { class: 'mono' }, r.error)) : null,
    r && !errorOnly ? h('ul', { class: 'step-facts' },
      r.timed_out ? h('li', null, h('strong', null, 'Timed out')) : null,
      fact('Exit code', r.exit_code != null ? r.exit_code : 'none reported')) : (errorOnly ? null : h('p', { class: 'hint' }, 'No record saved yet.')),
    r && !errorOnly ? [outputBlock('Standard output', r.stdout), outputBlock('Standard error', r.stderr), resultBlock(r.output)] : null);
}

const MAX_LOCAL_PREVIEW = 65536;
const leafName = (value) => String(value).split(/[\\/]/).pop();
const toHex = (buf) => [...new Uint8Array(buf)].map((b) => b.toString(16).padStart(2, '0')).join('');

// The operator's own copy is read only in this page's memory, shown as text and dropped when the selection changes.
// Name, length and the cap are checked from file metadata before any byte is read; nothing is uploaded or stored.
async function previewLocalFile(proof, ref, file, output) {
  const settle = (message) => { if (output.isConnected) output.append(h('p', { class: 'hint hint-warn', role: 'alert' }, message)); };
  const expected = leafName(ref.value);
  if (file.name !== expected) return settle(`That file is named "${file.name}"; the report names "${expected}".`);
  if (file.size > MAX_LOCAL_PREVIEW) return settle('That file is over the 64 KiB preview limit; nothing was read.');
  if (file.size !== proof.size_bytes) return settle(`That file's length (${file.size} bytes) differs from the reported ${proof.size_bytes} bytes; nothing was read.`);
  if (!globalThis.crypto?.subtle) return settle('This page cannot verify files here (no secure context); nothing was read.');
  try {
    const bytes = await file.arrayBuffer();
    if (!output.isConnected) return;
    if (toHex(await crypto.subtle.digest('SHA-256', bytes)) !== proof.sha256) return settle('That file does not match the reported SHA-256; it is not shown.');
    if (!output.isConnected) return;
    const text = new TextDecoder('utf-8', { fatal: true }).decode(bytes);
    output.append(h('div', { class: 'ref-preview' }, h('p', { class: 'hint' }, `Your local copy of ${file.name}, verified against the reported digest; it stays in this page.`), h('pre', { class: 'pre' }, text)));
  } catch (err) {
    settle(err instanceof TypeError ? 'That file is not valid UTF-8 text; it is not shown.' : 'That file could not be read.');
  }
}

// A control exists only when the server reported a digest for this exact ref of the latest settled attempt.
export const canPreviewRef = (ref, step, isCurrent, index) => ref.kind === 'file' && step.status === 'done' && isCurrent
  && step.ref_preview?.index === index && /^[0-9a-f]{64}$/.test(step.ref_preview.sha256 || '') && Number.isInteger(step.ref_preview.size_bytes);

export const localPreviewKey = (runId, step, index, ref) => JSON.stringify([runId, step.step_key, step.id, step.attempt,
  index, ref.value, step.ref_preview.sha256, step.ref_preview.size_bytes]);

export function refPreviewControls(runId, step, index, ref) {
  const proof = step.ref_preview;
  const slot = h('div');
  const choose = () => {
    const picker = h('input', { type: 'file' });
    picker.addEventListener('change', () => {
      const file = picker.files?.[0];
      if (!file || !slot.isConnected) return;
      // Replacing the output invalidates earlier reads, even a second choice for the same ref.
      const output = h('div');
      slot.replaceChildren(output);
      previewLocalFile(proof, ref, file, output);
    });
    picker.click();
  };
  // One element carries the proof identity, so an obsolete control and its output can be detached together.
  return h('span', { class: 'ref-local-preview', 'data-preview-key': localPreviewKey(runId, step, index, ref) },
    h('button', { type: 'button', class: 'btn btn-xs', onclick: choose }, 'Choose a local file to preview'),
    h('span', { class: 'hint' }, ' Preview a matching local copy; nothing is sent.'),
    slot);
}

export function stepDeliverables(run, step, { historical = false, listOnly = false } = {}) {
  const refs = Array.isArray(step.refs) ? step.refs : [];
  if (!refs.length) return h('p', { class: 'hint' }, 'No deliverables reported.');
  const current = latestAttempt(run, step.step_key)?.id === step.id;
  return h('ul', { class: historical ? 'step-refs-history' : 'step-refs' }, refs.map((r, i) => h('li', null, `${r.kind} ${r.label}: `, h('span', { class: 'mono' }, String(r.value)),
    listOnly ? null : canPreviewRef(r, step, current, i) ? (historical
      ? h('p', { class: 'hint' }, 'Select this step to preview a matching local copy.')
      : [' ', refPreviewControls(run.id, step, i, r)]) :
      r.kind === 'file' ? h('p', { class: 'hint' }, 'No inspectable file version available for this report.') : null)));
}

// Reports, corrections and references are the persisted fields of this exact step row.
// No read of the current workspace or unscoped session history can substitute for them.
export function attemptRecord(run, a, historical = false) {
  return h('div', { class: 'attempt-record' },
    a.output_summary ? h('p', { class: 'pre' }, a.output_summary) : null,
    a.note ? h('p', { class: 'pre' }, h('strong', null, 'Note: '), a.note) : null,
    a.artifact_id && a.artifact_version != null ? h('p', { class: 'hint' }, 'Artifact ', a.artifact_id, ' · version ', String(a.artifact_version)) : null,
    (a.refs || []).length ? stepDeliverables(run, a, { historical }) :
      a.kind !== 'gate' ? h('p', { class: 'hint' }, a.output_summary ? 'No inspectable file was reported.' : 'No deliverables reported.') : null);
}

export function stepInspector(run, key, rerender, surface = 'page') {
  const slug = (value) => String(value).replace(/[^A-Za-z0-9_-]+/g, '-');
  const box = h('aside', { id: `step-inspector-${surface}-${slug(run.id ?? `def-${run.workflow_id}`)}`, class: 'card panel step-inspector', 'aria-label': 'Step inspector' });
  const step = flattenSteps(run.definition?.steps).find((s) => s.key === key);
  const identity = run.id != null ? `Run ${run.id} · executed definition revision ${run.definition_revision}`
    : `Workflow definition revision ${run.definition_revision} · not executed`;
  if (!step) {
    box.append(h('h2', null, 'Step details'), h('p', { class: 'hint' }, 'Select a step in the graph to inspect it. Selecting never approves, retries or runs anything.'));
    return box;
  }
  const attempts = attemptsOf(run, key);
  const latest = attempts.at(-1);
  box.append(h('h2', null, step.key, ' ', h('span', { class: 'badge' }, step.kind)),
    h('p', { class: 'hint' }, run.id != null ? runNumber(run) != null ? `Run ${runNumber(run)}. ` : 'Workflow run. ' : 'Workflow definition. ',
      'Selecting a step only shows it; approvals and retries stay on their own controls.'));
  if (step.kind === 'task') {
    // A task binds its role to an agent by name when the run starts, so
    // there is no agent preview here the way a mission step has one.
    box.append(h('section', null, h('h3', null, 'Task definition'),
      h('p', null, 'Role: ', h('strong', null, step.role || 'none'), ' · The agent binds by name when the run starts.'),
      step.model ? h('p', null, 'Configured model or tier: ', h('span', { class: 'pill' }, step.model)) : null,
      h('p', null, 'Failure policy: ', h('strong', null, step.failure_policy || 'fail_run'),
        step.retry_limit != null ? ` · Retry limit: ${step.retry_limit}` : ''),
      step.gate_policy ? h('p', null, 'Gate policy: evaluator ', h('strong', null, step.gate_policy.evaluator?.role || step.gate_policy.evaluator || 'none')) : null,
      h('p', { class: 'hint' }, 'Typed I/O: ', step.input_schema ? 'input schema set' : 'no input schema',
        ' · ', step.output_schema ? 'output schema set' : 'no output schema', '.')));
  }
  if (step.kind === 'mission') {
    if (!MOCK) loadPreview(run, key, rerender, surface);
    box.append(h('section', null, h('h3', null, 'Definition preview'),
      h('p', { class: 'hint' }, run.id != null ? 'What the definition composes for this step. It is not a record of what executed; see Executed attempts.'
        : 'What this definition composes for the step. Nothing has run.'),
      step.model ? h('p', null, 'Configured model or tier: ', h('span', { class: 'pill' }, step.model)) : null,
      previewBlock(previews.get(previewKey(run, key, surface)), step, run)));
  }
  if (step.kind === 'parallel') box.append(h('section', null, h('h3', null, 'Parallel join'),
    h('p', { class: 'hint' }, `Completes only when its ${(step.steps || []).length} child step${(step.steps || []).length === 1 ? '' : 's'} (${(step.steps || []).map((s) => s.key).join(', ') || 'none'}) have finished; steps that depend on it wait for this join.`)));
  if (step.kind === 'script') box.append(h('section', null, h('h3', null, 'Script definition'), h('p', { class: 'mono' }, [step.command, ...(step.args || [])].join(' ')),
    h('p', { class: 'hint' }, `Timeout ${step.timeout_seconds} s. Run and Trust decisions stay in the Start run dialog.`)));
  if (run.id != null) {
    box.append(h('section', null, h('h3', null, 'Executed attempts'),
      attempts.length ? h('ol', { class: 'step-attempts' }, attempts.map((a) => h('li', null, h('strong', null, attemptLabel(a)), ` · ${a.status}`,
        a.task_id != null ? [' · ', h('button', { type: 'button', class: 'linkish', onclick: () => openTask(a.task_id) }, a.mission_code || `T-${a.task_id}`)] : null,
        a.route ? ` · route ${a.route}` : null, ' ', timeEl(a.created_at),
        a.id === latest?.id ? h('span', { class: 'hint' }, ' · Current') :
          h('details', null, h('summary', null, 'Report and native details'), attemptRecord(run, a, true),
            technicalDetails('Native details', telemetryBlock(a.telemetry)))))) : h('p', { class: 'hint' }, 'Not started. There is no executed attempt yet.')));
    if (latest) {
      if (step.kind === 'script') box.append(h('section', null, h('h3', null, 'Script record'), receiptView(latest)));
      box.append(h('section', null, h('h3', null, 'Current report and deliverables'), attemptRecord(run, latest)));
    }
  }
  box.append(technicalDetails('Technical details', [h('p', null, identity),
    latest ? h('p', { class: 'mono' }, `Step ID ${latest.id}`) : null,
    latest ? h('section', null, h('h3', null, `Native details · ${attemptLabel(latest)}`), telemetryBlock(latest.telemetry)) : null]));
  return box;
}

export function runTelemetry(run) {
  const t = run?.telemetry;
  if (!t) return null;
  const parts = [`${t.attempts} attempts`, `${t.reworks} reworks`];
  if (t.tool_calls_recorded != null) parts.push(`${t.tool_calls_recorded} tool calls recorded`);
  if (t.elapsed_ms != null) parts.push(`${(t.elapsed_ms / 1000).toFixed(1)} s elapsed`);
  for (const [name, value] of Object.entries(t.tokens || {})) parts.push(`${name} ${value}`);
  if (t.tokens && t.agent_runs != null && t.usage_runs != null && t.usage_runs < t.agent_runs) parts.push(`partial: ${t.usage_runs} of ${t.agent_runs} runs reported tokens`);
  return parts.join(' · ');
}
