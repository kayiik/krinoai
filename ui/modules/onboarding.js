// First-run setup: detect installed CLIs, pick the Assistant's runtime, then add starter
// agents. Read-only until the final "Finish setup"; the server applies everything in one
// transaction (POST /api/onboarding/apply).
import { $, K, api, desk, h, hooks, isWindows, ls, poll, toast } from './core.js';

const STARTERS = {
  coder: {
    title: 'Coder',
    blurb: 'Implements, fixes and tests changes in code repositories.',
    permissions: 'guarded',
  },
  writer: {
    title: 'Writer',
    blurb: 'Researches topics and writes clear documents, plans and summaries.',
    permissions: 'guarded',
  },
  analyst: {
    title: 'Analyst',
    blurb: 'Investigates data, incidents and systems, and reports findings with evidence.',
    permissions: 'read-only',
  },
};
const PERMISSIONS = ['guarded', 'read-only', 'autopilot'];

let scan = null;
let scanError = '';
let scanning = false;
let step = 0;
let chosen = null;
let manualPath = '';
let placeholder = false;
let primaryChoice = null;
let primaryName = '';
let busy = false;
let applyError = '';
let applied = false;
let bannerDismissed = false;
const starters = Object.fromEntries(Object.entries(STARTERS).map(([id, meta]) => [id, {
  on: false,
  name: meta.title,
  runtime: '',
  model: '',
  permissions: meta.permissions,
  engineering: id === 'coder',
}]));

export const isOnboardingPending = () => !applied && desk().settings?.onboarding_state === 'pending';

const sameChoice = (a, b) => a && b && a.driver === b.driver && (a.existing_runtime || null) === (b.existing_runtime || null);
const choiceLabel = (t) => t?.label || t?.driver || 'CLI';

async function loadScan() {
  if (scanning) return;
  scanning = true;
  scanError = '';
  try {
    scan = await api('GET', '/api/onboarding/scan');
  } catch (err) {
    scanError = err.message || 'Could not look for installed CLIs.';
  } finally {
    scanning = false;
    hooks.render();
  }
}

function field(label, control, hint) {
  return h('label', { class: 'field' }, h('span', null, label), control, hint ? h('span', { class: 'hint' }, hint) : null);
}

function statusChip(status) {
  const text = status === 'ready' ? 'Ready' : status === 'outdated' ? 'Outdated' : 'Missing';
  return h('span', { class: `onboarding-status is-${status || 'missing'}` }, text);
}

function authHint(template) {
  const auth = template?.auth || {};
  if (auth.state === 'ready') return 'Auth configured';
  if (!auth.command) return null;
  if (auth.state === 'unknown') return `Auth not checked — sign in if needed: ${auth.command}`;
  return `Sign in: ${auth.command}`;
}

function readyChoices() {
  return (scan?.templates || []).filter((template) => template.status === 'ready' || template.existing_runtime);
}

function continueFromScan() {
  const ready = readyChoices();
  if (!chosen && !placeholder && ready.length) chosen = ready[0];
  if (!chosen && !placeholder) return;
  if (placeholder) primaryChoice = null;
  else primaryChoice = chosen;
  if (primaryChoice && !manualPath) manualPath = primaryChoice.path || '';
  primaryName = primaryChoice ? choiceLabel(primaryChoice) : 'Placeholder CLI';
  step = 1;
  applyError = '';
  hooks.render();
}

function scanStep(root) {
  const templates = scan.templates;
  const ready = readyChoices();
  const rows = templates.map((template) => {
    const auth = authHint(template);
    return h('label', {
      class: `onboarding-row${sameChoice(chosen, template) ? ' is-selected' : ''}`,
    },
    h('input', {
      type: 'radio',
      name: 'onboarding-template',
      checked: sameChoice(chosen, template),
      onchange: () => { chosen = template; placeholder = false; manualPath = template.path || ''; hooks.render(); },
    }),
    h('span', { class: 'grow' },
      h('strong', null, choiceLabel(template)),
      h('span', { class: 'onboarding-path' }, template.path || template.note || 'Not on PATH'),
      template.version ? h('span', { class: 'onboarding-version' }, template.version) : null,
      auth ? h('span', { class: 'onboarding-version' }, auth) : null),
    statusChip(template.status));
  });
  const canContinue = placeholder || (chosen && (chosen.status === 'ready' || chosen.existing_runtime || manualPath.trim()));
  root.replaceChildren(
    h('div', { class: 'page-head' },
      h('div', { class: 'grow' },
        h('h1', null, 'Set up Krino'),
        h('p', { class: 'page-sub' }, 'Krino runs your agents on a CLI you already have. Nothing is installed or downloaded here.'))),
    h('ol', { class: 'onboarding-steps' },
      h('li', { class: 'is-current' }, '1. Find your CLI'),
      h('li', null, '2. Primary runtime'),
      h('li', null, '3. Agents')),
    scanError ? h('p', { class: 'hint hint-warn', role: 'alert' }, scanError) : null,
    h('section', { class: 'card panel' },
      h('div', { class: 'onboarding-head' },
        h('div', { class: 'grow' }, h('h2', null, 'Installed CLIs')),
        h('button', { type: 'button', class: 'btn', disabled: scanning, onclick: () => { scan = null; void loadScan(); } },
          scanning ? 'Scanning…' : 'Rescan')),
      h('div', { class: 'onboarding-list' }, rows),
      h('div', { class: 'onboarding-manual' },
        field('Executable path override (optional)',
          h('input', {
            type: 'text',
            value: manualPath,
            placeholder: chosen?.path || (isWindows() ? 'C:\\path\\to\\the\\cli.exe' : '/usr/local/bin/the-cli'),
            oninput: (event) => { manualPath = event.target.value; },
          }),
          'Use this when the CLI is installed somewhere Krino cannot find.')),
      h('label', { class: 'onboarding-check' },
        h('input', { type: 'checkbox', checked: placeholder, onchange: (event) => { placeholder = event.target.checked; if (placeholder) chosen = null; hooks.render(); } }),
        h('span', null, 'Nothing is ready — create a placeholder runtime and finish the CLI later')),
      h('div', { class: 'form-actions' },
        h('button', { type: 'button', class: 'btn btn-primary', disabled: !canContinue, onclick: continueFromScan }, 'Continue'))),
  );
}

function primaryStep(root) {
  const choices = readyChoices();
  const options = choices.map((template) => {
    const auth = authHint(template);
    return h('label', {
      class: `onboarding-row${sameChoice(primaryChoice, template) ? ' is-selected' : ''}`,
    },
    h('input', {
      type: 'radio',
      name: 'onboarding-primary',
      checked: sameChoice(primaryChoice, template),
      onchange: () => {
        primaryChoice = template;
        placeholder = false;
        primaryName = choiceLabel(template);
        if (!manualPath && template.path) manualPath = template.path;
        hooks.render();
      },
    }),
    h('span', { class: 'grow' },
      h('strong', null, choiceLabel(template)),
      h('span', { class: 'onboarding-path' }, template.path || template.note || 'Configured runtime'),
      template.existing_runtime ? h('span', { class: 'onboarding-version' }, `Existing instance · ${template.existing_runtime}`) : null,
      auth ? h('span', { class: 'onboarding-version' }, auth) : null),
    statusChip(template.status));
  });
  const placeholderOption = h('label', { class: `onboarding-row${placeholder ? ' is-selected' : ''}` },
    h('input', {
      type: 'radio',
      name: 'onboarding-primary',
      checked: placeholder,
      onchange: () => { placeholder = true; primaryChoice = null; primaryName = 'Placeholder CLI'; hooks.render(); },
    }),
    h('span', { class: 'grow' },
      h('strong', null, 'Placeholder runtime'),
      h('span', { class: 'onboarding-path' }, 'Create it now, point it at a real CLI later. Missions will wait until it exists.')),
    statusChip('missing'));
  const canContinue = (placeholder && primaryName.trim()) || (primaryChoice && primaryName.trim());
  root.replaceChildren(
    h('div', { class: 'page-head' },
      h('div', { class: 'grow' },
        h('h1', null, 'Primary runtime'),
        h('p', { class: 'page-sub' }, 'The Assistant uses this runtime. Mission agents can use it too, or their own.'))),
    h('ol', { class: 'onboarding-steps' },
      h('li', { class: 'is-done' }, '1. Find your CLI'),
      h('li', { class: 'is-current' }, '2. Primary runtime'),
      h('li', null, '3. Agents')),
    h('section', { class: 'card panel' },
      h('div', { class: 'onboarding-list' }, options, placeholderOption),
      field('Name this runtime',
        h('input', { type: 'text', value: primaryName, oninput: (event) => { primaryName = event.target.value; } })),
      primaryChoice?.driver === 'opencode-acp' || placeholder
        ? field('Executable path', h('input', {
          type: 'text',
          value: manualPath,
          placeholder: primaryChoice?.path || (isWindows() ? 'C:\\path\\to\\opencode.exe' : '/usr/local/bin/opencode'),
          oninput: (event) => { manualPath = event.target.value; },
        }), placeholder ? 'This may point at a CLI you have not installed yet.' : null)
        : null,
      h('div', { class: 'form-actions' },
        h('button', { type: 'button', class: 'btn', onclick: () => { step = 0; hooks.render(); } }, 'Back'),
        h('button', { type: 'button', class: 'btn btn-primary', disabled: !canContinue, onclick: () => { step = 2; hooks.render(); } }, 'Continue'))),
  );
}

function starterCard(id) {
  const meta = STARTERS[id];
  const state = starters[id];
  return h('div', { class: `card onboarding-agent${state.on ? ' is-on' : ''}` },
    h('label', { class: 'onboarding-agent-head' },
      h('input', { type: 'checkbox', checked: state.on, onchange: (event) => { state.on = event.target.checked; hooks.render(); } }),
      h('span', { class: 'grow' }, h('strong', null, meta.title), h('span', { class: 'hint' }, meta.blurb))),
    state.on ? h('div', { class: 'form-grid' },
      field('Name', h('input', { type: 'text', value: state.name, oninput: (event) => { state.name = event.target.value; } })),
      field('Runtime', h('select', { onchange: (event) => { state.runtime = event.target.value; } },
        h('option', { value: '', selected: state.runtime === '' }, 'Primary runtime (new)'),
        (desk().runtimes || []).map((runtime) => h('option', {
          value: runtime.id,
          selected: state.runtime === runtime.id,
        }, runtime.name || runtime.id)))),
      field('Model (optional)', h('input', {
        type: 'text',
        value: state.model,
        placeholder: 'tier:default or a model id',
        oninput: (event) => { state.model = event.target.value; },
      })),
      field('Permissions', h('select', { onchange: (event) => { state.permissions = event.target.value; } },
        PERMISSIONS.map((permission) => h('option', { value: permission, selected: state.permissions === permission }, permission)))),
      id === 'coder'
        ? h('label', { class: 'onboarding-check' },
          h('input', { type: 'checkbox', checked: state.engineering, onchange: (event) => { state.engineering = event.target.checked; } }),
          h('span', null, 'Attach the Engineering pack'))
        : null) : null);
}

function startersStep(root) {
  const selected = Object.entries(starters).filter(([, state]) => state.on);
  root.replaceChildren(
    h('div', { class: 'page-head' },
      h('div', { class: 'grow' },
        h('h1', null, 'Your agents'),
        h('p', { class: 'page-sub' }, 'The Assistant is always there. Pick optional starter agents; you can add more later.'))),
    h('ol', { class: 'onboarding-steps' },
      h('li', { class: 'is-done' }, '1. Find your CLI'),
      h('li', { class: 'is-done' }, '2. Primary runtime'),
      h('li', { class: 'is-current' }, '3. Agents')),
    h('section', { class: 'card panel onboarding-assistant' },
      h('div', { class: 'grow' },
        h('strong', null, desk().settings?.assistant_name || 'Assistant'),
        h('span', { class: 'hint' }, `Uses ${primaryChoice ? choiceLabel(primaryChoice) : primaryName}. Manage the desk through conversation.`)),
      h('span', { class: 'onboarding-status is-ready' }, 'Always on')),
    h('div', { class: 'onboarding-head' },
      h('div', { class: 'grow' }, h('h2', null, 'Starter agents')),
      h('button', { type: 'button', class: 'btn', onclick: () => {
        starters.coder.on = true;
        hooks.render();
      } }, 'Select recommended')),
    h('div', { class: 'onboarding-agents' },
      Object.keys(STARTERS).map(starterCard)),
    applyError ? h('p', { class: 'hint hint-warn', role: 'alert' }, applyError) : null,
    h('p', { class: 'hint' }, selected.length
      ? `${selected.length} starter ${selected.length === 1 ? 'agent' : 'agents'} will be created.`
      : 'Assistant only: you can add your first worker agent any time from Agents.'),
    h('div', { class: 'form-actions' },
      h('button', { type: 'button', class: 'btn', disabled: busy, onclick: () => { step = 1; hooks.render(); } }, 'Back'),
      h('button', { type: 'button', class: 'btn btn-primary', disabled: busy, onclick: finish }, busy ? 'Finishing…' : 'Finish setup')));
}

async function finish() {
  if (busy) return;
  busy = true;
  applyError = '';
  hooks.render();
  const primary = primaryChoice
    ? (primaryChoice.existing_runtime
      ? { template: primaryChoice.driver, existing: primaryChoice.existing_runtime }
      : {
        template: primaryChoice.driver,
        name: primaryName.trim() || choiceLabel(primaryChoice),
        executable: manualPath.trim() || primaryChoice.path || undefined,
      })
    : {
      template: 'opencode-acp',
      name: primaryName.trim() || 'Placeholder CLI',
      executable: manualPath.trim() || undefined,
    };
  const chosenStarters = Object.entries(starters)
    .filter(([, state]) => state.on)
    .map(([template, state]) => ({
      template,
      name: state.name.trim() || STARTERS[template].title,
      runtime: state.runtime || undefined,
      model: state.model.trim() || undefined,
      permissions: state.permissions,
      addons: template === 'coder' && state.engineering ? ['engineering'] : [],
    }));
  try {
    await api('POST', '/api/onboarding/apply', { primary_runtime: primary, starters: chosenStarters });
    applied = true;
    ls.set(K.firstUse, true);
    bannerDismissed = false;
    toast('Setup complete.');
    hooks.onboarded?.();
    await poll();
  } catch (err) {
    applyError = err.message || 'Krino could not finish setup.';
    busy = false;
    step = 2;
    hooks.render();
  }
}

export function renderOnboarding() {
  const root = $('#onboarding');
  if (!root) return;
  if (!scan && !scanning) { void loadScan(); }
  if (!scan) {
    root.replaceChildren(h('div', { class: 'page-head' }, h('div', { class: 'grow' },
      h('h1', null, 'Set up Krino'),
      h('p', { class: 'page-sub' }, scanError || 'Looking for installed CLIs…'))));
    return;
  }
  if (step === 0) scanStep(root);
  else if (step === 1) primaryStep(root);
  else startersStep(root);
}

// A persistent nudge after setup: the required worker reminder when assistant-only, plus
// an optional first-use checklist for the browser that just finished the wizard.
export function renderSetupBanner() {
  const box = $('#setup-banner');
  if (!box) return;
  const settings = desk().settings || {};
  const hasWorker = (desk().agents || []).some((agent) => !agent.builtin);
  const marker = ls.get(K.firstUse, null);
  const workerReminder = settings.onboarding_state === 'applied'
    && settings.agent_seeding === 'assistant-only'
    && !hasWorker;
  const showWorker = workerReminder && !bannerDismissed;
  const showChecklist = marker === true && settings.onboarding_state === 'applied' && !bannerDismissed;
  const show = showWorker || showChecklist;
  box.hidden = !show;
  if (!show) { box.replaceChildren(); return; }
  const checklist = showChecklist
    ? h('div', { class: 'setup-checklist' },
      h('strong', null, 'Optional next steps'),
      h('ul', null,
        h('li', null, h('a', { href: '#/connections' }, 'Connect GitHub'), ' — optional. Use a GitHub App, or OAuth with a project and “Expire user authorization tokens” enabled.'),
        h('li', null, h('a', { href: '#/addons' }, 'Add an add-on or MCP server'), ' — optional. MCP authentication uses static headers or environment variables; interactive OAuth is not supported yet.'),
        h('li', null, h('a', { href: '#/settings/clis' }, 'Pair a remote machine'), ' — optional. Requires a Linux x86_64 worker with a TLS certificate and secret environment variable.')))
    : null;
  box.replaceChildren(
    h('div', { class: 'setup-banner-body' },
      showWorker
        ? h('div', { class: 'setup-banner-row' },
          h('span', { class: 'grow' }, 'Finish setup: add your first agent so missions can run.'),
          h('a', { class: 'btn btn-primary', href: '#/agents' }, 'Choose an agent'))
        : null,
      checklist),
    h('button', {
      type: 'button',
      class: 'icon-btn',
      'aria-label': 'Dismiss setup reminder',
      onclick: () => {
        bannerDismissed = true;
        if (ls.get(K.firstUse, null) === true) ls.set(K.firstUse, false);
        renderSetupBanner();
      },
    }, '×'));
}
