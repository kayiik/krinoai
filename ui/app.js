// Krino desk: the workbench entrypoint. It owns routing, the render pass and boot; everything
// else lives in ui/modules (served at /ui/modules/<name>).
import { $, $$, MOCK, TOKEN_KEY, activeProject, api, assistantSessionId, auth, desk, emptyEl, h, hooks, icon, inProject, isSignedIn, linkTokenMatch, loadingEl, markStale, poll, pollSoon, readToken, retireConnection, route, safeDecode, setSig, sigOf, store, toast, ui, wsName } from './ui/modules/core.js';
import { INBOX_FILTERS, inFilter, isLimit, needInProject, needKey, renderGroupedInto, renderNeedsInto, scopeGroup } from './ui/modules/inbox.js';
import { leaveInspector, renderInspector, setupInspector } from './ui/modules/inspector.js';
import { autoGrow, enterSession, focusAsk, leaveSession, renderAsk, renderSession, setupAsk, setupComposer, sv, talkToAssistant } from './ui/modules/session.js';
import { connectPendingSends, setupComposers, showWithdrawnInboxDrafts } from './ui/modules/composer.js';
import { resetStepInspector } from './ui/modules/workflows.js';
import { closeRail, renderConn, renderCounts, renderDatalist, renderGlossary, renderIdentity, inboxProject, reconcileRouteScope, renderNav, renderProjectScope, setProject, setupKeys, setupPalette, setupProjectScope, setupRail, updateTitle } from './ui/modules/shell.js';
import { enterAgentPage, enterProject, enterSettings, leaveAgentPage, leaveProject, leaveSettings, leaveWorkflowRun, loadAddons, loadProjects, loadWorkflowRun, renderAddonsPage, renderAgentPage, renderAgentsPage, renderProject, renderProjectsPage, renderSettings, renderWorkflowRun, renderWorkflowsPage, retireWorkflowForms, setupAddonDialog, setupAgentsPage, setupDialogs, setupProjects, setupSettings, workflowEditor } from './ui/modules/views.js';
import { renderConnectionsPage } from './ui/modules/connections.js';
import { enterItem, leaveItem, renderItem } from './ui/modules/item.js';
import { renderAgents, renderBoard, renderEarlierConversations, renderHomeBrief, renderTaskDialog, renderWork, setupNewWork, setupSideForms, setupTabs, staleConversationDirectory } from './ui/modules/work.js';
import { isOnboardingPending, renderOnboarding, renderSetupBanner } from './ui/modules/onboarding.js';

// ---------- render, auth, routing ----------

let homeScroll = 0;

function render() {
  if (store.authFailed) return;
  renderCounts();
  renderConn();
  if (store.desk) reconcileRouteScope();
  renderNav();
  renderIdentity();
  updateTitle();
  renderProjectScope();
  if (!store.desk) return;
  renderSetupBanner();
  if (isOnboardingPending()) {
    $('#btn-new').disabled = true;
    showView('onboarding');
    renderOnboarding();
    return;
  }
  $('#btn-new').disabled = false;
  const liveNeeds = new Map((desk().needs_you || []).map(n => [needKey(n), n.session_id]));
  showWithdrawnInboxDrafts(liveNeeds);
  for (const key of ui.done.keys()) if (key.startsWith('replied:') && !liveNeeds.has(key.slice(8))) ui.done.delete(key);
  for (const key of ui.formOpen.keys()) if (!liveNeeds.has(key)) ui.formOpen.delete(key);
  renderDatalist();
  if (route.view !== 'inbox') ui.inboxScope = '';
  if (route.view !== 'missions' && route.view !== 'project') staleConversationDirectory();
  switch (route.view) {
    case 'assistant': renderAssistant(); break;
    case 'session': renderSession(); break;
    case 'agents': renderAgentsPage(); break;
    case 'agent': renderAgentPage(); break;
    case 'projects': renderProjectsPage(); break;
    case 'project': renderProject(); break;
    case 'item': renderItem(); break;
    case 'addons': renderAddonsPage(); break;
    case 'workflows': renderWorkflowsPage(); break;
    case 'workflow-run': renderWorkflowRun(); break;
    case 'connections': renderConnectionsPage(); break;
    case 'inbox': renderInbox(); break;
    case 'missions': renderMissions(); break;
    case 'settings': renderSettings(); break;
    case 'glossary': renderGlossary(); break;
    default: renderHome();
  }
  if (ui.taskOpen != null) renderTaskDialog();
}

function renderHome() {
  renderHomeBrief();
  renderInspector();
}

// Opening Assistant is read-only. A standing conversation starts only on send.
function renderAssistant() {
  const sid = assistantSessionId();
  if (sid) enterSession(sid, sv.assistant);
  else if (sv.id) leaveSession();
  $('#sec-ask').hidden = !!sid;
  $('#view-session').classList.toggle('no-assistant', !sid);
  renderAsk();
  if (sid) renderSession();
  else autoGrow($('#ask-input'));
  if (ui.focusAsk) requestAnimationFrame(focusAsk);
}

function renderInbox() {
  const project = inboxProject();
  const d = desk();
  // An item whose folder isn't known stays in view: the Inbox never hides what needs you by guessing.
  const inScope = (n) => needInProject(n, project);
  const all = d.needs_you || [];
  const limits = all.filter((n) => isLimit(n) && inScope(n));
  const needs = all.filter((n) => !isLimit(n) && inScope(n));
  const visible = (n) => !isLimit(n) && inScope(n) && inFilter(n, ui.inboxFilter);
  const where = project ? ` in ${wsName(project)}` : '';
  const chosen = INBOX_FILTERS.find((f) => f.id === ui.inboxFilter) || INBOX_FILTERS[0];
  $('#sec-needs').classList.toggle('has-needs', needs.length > 0);
  renderFilters(needs);
  const empty = () => (chosen.id === 'all'
    ? emptyEl('check', limits.length ? 'Only paused limits need you.' : project ? `Nothing needs you${where}.` : 'Your Inbox is clear.',
      limits.length ? 'Open Limits below to review them.' : 'Agents ask here when something needs your judgment.')
    : emptyEl('check', `Nothing under ${chosen.label}${where}.`, 'Choose All to see everything that needs you.'));
  const emptySig = `empty${where}:${chosen.id}:${limits.length}`;
  if (Array.isArray(d.grouped_needs)) {
    const groups = d.grouped_needs.map((g) => scopeGroup(g, visible)).filter((g) => g.items.length);
    renderGroupedInto($('#needs-list'), groups, empty, emptySig);
  } else {
    renderNeedsInto($('#needs-list'), needs.filter(visible), empty, false, emptySig);
  }
  const others = all.filter((n) => !isLimit(n) && !inScope(n)).length;
  const more = $('#needs-more');
  if (setSig(more, sigOf(others, project))) {
    more.replaceChildren(others ? h('button', { type: 'button', class: 'linkish more-row', onclick: () => setProject('') },
      `Show ${others} more from other projects`) : '');
  }
  const box = $('#sec-limits');
  box.hidden = !limits.length;
  $('#limits-title').textContent = limits.length ? `Limits · ${limits.length} paused` : 'Limits';
  renderNeedsInto($('#limits-list'), limits, null);
}

// Each tab names what it shows and how many cards it holds; the counts come from the same cards the list shows.
function renderFilters(needs) {
  const box = $('#needs-filters');
  const counts = INBOX_FILTERS.map((f) => needs.filter((n) => inFilter(n, f.id)).length);
  if (!setSig(box, sigOf(ui.inboxFilter, counts))) return;
  box.replaceChildren(...INBOX_FILTERS.map((f, i) => h('button', {
    type: 'button', class: 'chip filter-chip', 'aria-pressed': String(f.id === ui.inboxFilter),
    onclick: () => { ui.inboxFilter = f.id; render(); },
  }, f.label, ' ', h('span', { class: 'count-pill', 'data-filter-count': f.id }, String(counts[i])))));
}

function renderMissions() {
  const project = activeProject();
  $('#claude-task').hidden = desk().settings?.generic_harness?.protocol !== 'claude-print-v1';
  renderAgents(project);
  renderWork(project);
  renderBoard();
  renderEarlierConversations();
}

const VIEW_IDS = {
  home: '#view-home', assistant: '#view-session', session: '#view-session', agents: '#view-agents', agent: '#view-agent',
  connections: '#view-connections',
  projects: '#view-projects', project: '#view-project', item: '#view-item', addons: '#view-addons',
  workflows: '#view-workflows', 'workflow-run': '#view-workflow-run',
  inbox: '#view-inbox', missions: '#view-missions', settings: '#view-settings', glossary: '#view-glossary',
  onboarding: '#view-onboarding',
};

function showView(name) {
  if (name && isOnboardingPending()) name = 'onboarding';
  const shown = VIEW_IDS[name];
  for (const sel of new Set(Object.values(VIEW_IDS))) $(sel).hidden = sel !== shown;
  $('#view-session').classList.toggle('is-assistant', name === 'assistant');
  if (name !== 'assistant') {
    $('#view-session').classList.remove('no-assistant');
    $('#sec-ask').hidden = true;
  }
}

let authInfo = { configured: true, can_browser_setup: false, allow_remote: false };

function unlockDesk() {
  store.authFailed = false;
  $('#btn-new').disabled = false;
  $('#btn-settings').disabled = false;
  $('#view-auth').hidden = true;
  void connectPendingSends();
  $('#needs-list').replaceChildren(loadingEl('Loading your desk…'));
  applyRoute();
  poll();
}

function showAuth(rejected) {
  closeRail(false);
  renderIdentity();
  renderConn();
  renderNav();
  renderProjectScope();
  showView(null);
  const box = $('#view-auth');
  box.hidden = false;
  const setupMode = !authInfo.configured && authInfo.can_browser_setup;
  const errEl = h('p', { class: 'hint hint-warn', role: 'alert' }, rejected ? 'That access code or session was not accepted.' : '');
  const codeInput = h('input', {
    name: 'access_code',
    type: 'password',
    required: true,
    autocomplete: setupMode ? 'new-password' : 'current-password',
    placeholder: setupMode ? 'At least 6 characters' : 'Enter your access code',
  });
  const confirmInput = setupMode
    ? h('input', { name: 'confirm_code', type: 'password', required: true, autocomplete: 'new-password', placeholder: 'Repeat access code' })
    : null;
  const submitBtn = h('button', { type: 'submit', class: 'btn btn-primary' }, setupMode ? 'Create access code & open desk' : 'Sign in');
  const form = h('form', { class: 'form-grid', style: 'margin-top:12px', novalidate: true },
    h('label', { class: 'field' }, h('span', null, setupMode ? 'Choose an access code' : 'Access code'), codeInput),
    confirmInput ? h('label', { class: 'field' }, h('span', null, 'Confirm access code'), confirmInput) : null,
    errEl,
    h('div', { class: 'form-actions' }, submitBtn));
  form.addEventListener('submit', async (e) => {
    e.preventDefault();
    errEl.textContent = '';
    const code = codeInput.value.trim();
    if (!code) { errEl.textContent = 'Enter an access code.'; codeInput.focus(); return; }
    if (setupMode) {
      if (code.length < 6) { errEl.textContent = 'Access code must be at least 6 characters.'; codeInput.focus(); return; }
      if (confirmInput.value.trim() !== code) { errEl.textContent = 'Access codes do not match.'; confirmInput.focus(); return; }
    }
    submitBtn.disabled = true;
    try {
      const res = await fetch(setupMode ? '/api/auth/setup' : '/api/auth/login', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
        credentials: 'same-origin',
        body: JSON.stringify({ access_code: code }),
      });
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        errEl.textContent = data?.error?.message || 'Could not sign in.';
        submitBtn.disabled = false;
        codeInput.focus();
        return;
      }
      auth.cookie = true;
      authInfo.configured = true;
      toast(setupMode ? 'Access code created.' : 'Signed in.');
      unlockDesk();
    } catch {
      errEl.textContent = 'Krino is not reachable. Check that krino serve is running.';
      submitBtn.disabled = false;
    }
  });
  box.replaceChildren(h('div', { class: 'card auth' },
    h('h1', null, setupMode ? 'Set up your Krino access code' : 'Sign in to Krino'),
    h('p', null, setupMode
      ? 'Create an access code to protect your Krino desk. Your browser stays signed in across restarts with an HttpOnly session cookie.'
      : 'Enter the access code you chose during setup (or set via KRINO_ACCESS_CODE).'),
    form));
  $('#counts').replaceChildren();
  $('#btn-new').disabled = true;
  $('#btn-settings').disabled = true;
  requestAnimationFrame(() => codeInput.focus());
}

function leaveConnection() {
  retireConnection();
  leaveSession();
  leaveAgentPage();
  leaveSettings();
  leaveProject();
  leaveItem();
  leaveInspector();
  leaveWorkflowRun();
  retireWorkflowForms();
}

function onAuthFailed() {
  if (store.authFailed) return;
  store.authFailed = true;
  auth.token = '';
  auth.cookie = false;
  void connectPendingSends();
  try { sessionStorage.removeItem(TOKEN_KEY); } catch { /* storage unavailable */ }
  leaveConnection();
  showAuth(true);
}

function parseRoute() {
  const hash = location.hash || '';
  let m = hash.match(/^#\/session\/([^/?#]+)/);
  if (m) return { view: 'session', id: safeDecode(m[1]) };
  m = hash.match(/^#\/item\/([^/?#]+)/);
  if (m) return { view: 'item', id: safeDecode(m[1]) };
  m = hash.match(/^#\/agents\/([^/?#]+)/);
  if (m) return { view: 'agent', id: safeDecode(m[1]) };
  m = hash.match(/^#\/projects\/([^/?#]+)(?:\/(conversations|workflows))?/);
  if (m) return { view: 'project', id: safeDecode(m[1]), tab: m[2] };
  m = hash.match(/^#\/settings(?:\/(personalization|models|clis|defaults|access|advanced))?\/?$/);
  if (m) return { view: 'settings', tab: m[1] || 'personalization' };
  // GitHub OAuth returns to #/connections?code=…&state=… (the query
  // lands inside the fragment); accept it as the connections route.
  m = hash.match(/^#\/connections(?:\?[^#]*)?\/?$/);
  if (m) return { view: 'connections' };
  // GitHub OAuth also returns to the bare root (?code=…&state=…, no fragment).
  if (/^#?\/?$/.test(hash)) {
    const q = new URLSearchParams(location.search);
    if (q.get('code') && q.get('state')) return { view: 'connections' };
  }
  // The Inbox scope rides in the route: #/inbox?project=<id>. An empty value means all projects; a bare Inbox has none.
  m = hash.match(/^#\/inbox\/?(?:\?([^#]*))?$/);
  if (m) return { view: 'inbox', project: new URLSearchParams(m[1] || '').get('project') ?? undefined };
  for (const view of ['assistant', 'agents', 'projects', 'addons', 'workflows', 'missions', 'glossary']) {
    if (new RegExp(`^#/${view}/?$`).test(hash)) return { view };
  }
  m = hash.match(/^#\/workflow-run\/([^/?#]+)/);
  if (m) return { view: 'workflow-run', id: safeDecode(m[1]) };
  return { view: 'home' };
}

function applyRoute() {
  if (!MOCK && linkTokenMatch()) {
    const token = readToken();
    leaveConnection();
    auth.token = token;
    void connectPendingSends();
    if (token) {
      store.authFailed = false;
      $('#btn-new').disabled = false;
      $('#btn-settings').disabled = false;
      $('#view-auth').hidden = true;
      pollSoon();
    }
  }
  if (store.authFailed || !isSignedIn()) { showAuth(store.authFailed); return; }
  $('#view-auth').hidden = true;
  if (isOnboardingPending()) { showView('onboarding'); render(); return; }
  const prev = route.view;
  const prevId = route.id;
  Object.assign(route, { id: undefined, tab: undefined, project: undefined }, parseRoute());
  closeRail();
  if (route.view !== 'assistant') ui.focusAsk = false;
  if (prev === 'workflow-run' && (route.view !== prev || route.id !== prevId)) leaveWorkflowRun();
  if (prev === 'home' && route.view !== prev) leaveInspector();
  // No on-demand step preview requested by the view being left is kept for the next one.
  if (route.view !== prev || route.id !== prevId) resetStepInspector();
  if (route.view !== 'settings') ui.lastHash = location.hash;
  for (const dlg of $$('dialog[open]')) if (dlg.id === 'dlg-task') dlg.close();
  if (prev === 'home' && route.view !== 'home') homeScroll = window.scrollY;
  if (route.view !== 'session' && route.view !== 'assistant') leaveSession();
  if (route.view !== 'agent') leaveAgentPage();
  if (route.view !== 'settings') leaveSettings();
  if (route.view !== 'project') leaveProject();
  if (route.view !== 'item') leaveItem();
  showView(route.view);
  switch (route.view) {
    case 'workflow-run':
      loadWorkflowRun(route.id);
      window.scrollTo(0, 0);
      break;
    case 'workflows':
      renderWorkflowsPage();
      if (prev !== route.view) window.scrollTo(0, 0);
      break;
    case 'connections':
      renderConnectionsPage();
      if (prev !== route.view) window.scrollTo(0, 0);
      break;
    case 'session':
      markStale($('#sv-needs'));
      enterSession(route.id);
      if (prev !== 'session') window.scrollTo(0, 0);
      break;
    case 'assistant':
      markStale($('#sv-needs'));
      if (prev !== 'assistant') window.scrollTo(0, 0);
      break;
    case 'agent':
      enterAgentPage(route.id);
      window.scrollTo(0, 0);
      break;
    case 'item':
      enterItem(route.id);
      if (prev !== 'item') window.scrollTo(0, 0);
      break;
    case 'project':
      enterProject(route.id, route.tab);
      window.scrollTo(0, 0);
      break;
    case 'projects':
      renderProjectsPage();
      loadProjects();
      if (prev !== route.view) window.scrollTo(0, 0);
      break;
    case 'agents':
    case 'addons':
      if (!store.desk) $(route.view === 'agents' ? '#agents-roster' : '#addons-list').replaceChildren(loadingEl());
      if (route.view === 'addons') loadAddons();
      if (prev !== route.view) window.scrollTo(0, 0);
      break;
    case 'inbox':
      markStale($('#needs-list'));
      if (prev !== route.view) window.scrollTo(0, 0);
      break;
    case 'missions':
      $('#agents-list').querySelectorAll('[data-key]').forEach((el) => { el.dataset.sig = 'stale'; });
      if (prev !== route.view) window.scrollTo(0, 0);
      break;
    case 'settings':
      enterSettings(route.tab);
      if (prev !== route.view) window.scrollTo(0, 0);
      break;
    case 'glossary':
      if (prev !== route.view) window.scrollTo(0, 0);
      break;
    default:
      if (prev !== 'home') requestAnimationFrame(() => window.scrollTo(0, homeScroll));
  }
  render();
}

function setupStatic() {
  $('.brand-mark').appendChild(icon('logo'));
  for (const b of $$('.icon-btn[data-close]')) b.appendChild(icon('x'));
  for (const s of $$('.search-ico')) s.appendChild(icon('search', 'ico-sm'));
  $('.ico-agents').appendChild(icon('bot'));
  $('.ico-work').appendChild(icon('layers'));
  $('.ask-ico').appendChild(icon('sparkle'));
  $('.ask-send-ico').appendChild(icon('send'));
  $('#home-talk').addEventListener('click', (e) => {
    if (e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) return;
    e.preventDefault();
    talkToAssistant();
  });
  $('.more-ico')?.appendChild(icon('chevR', 'ico-sm'));
  for (const s of $$('.back-ico')) s.appendChild(icon('arrowL', 'ico-sm'));
  for (const s of $$('[data-ico]')) s.appendChild(icon(s.dataset.ico));
  $('.jump-ico').appendChild(icon('arrowDown', 'ico-sm'));
  for (const s of $$('.sum-ico')) s.appendChild(icon('plus', 'ico-sm'));
  // The skip link focuses the content without changing the route.
  $('.skip').addEventListener('click', (e) => { e.preventDefault(); $('#main').focus(); });
}

async function boot() {
  hooks.render = render;
  hooks.authFailed = onAuthFailed;
  hooks.onboarded = () => { applyRoute(); };
  if (!MOCK) auth.token = readToken();
  setupStatic();
  setupRail();
  setupPalette();
  setupInspector();
  setupTabs();
  setupSideForms();
  setupProjects();
  setupAsk();
  setupProjectScope();
  setupNewWork();
  setupSettings();
  setupDialogs();
  setupComposer();
  setupComposers();
  setupAgentsPage();
  setupAddonDialog();
  setupKeys();
  $('#workflow-add').addEventListener('click', () => workflowEditor());
  renderConn();
  window.addEventListener('hashchange', applyRoute);
  if (!MOCK && !auth.token) {
    try {
      const r = await fetch('/api/auth/status', { cache: 'no-store', credentials: 'same-origin' });
      if (r.ok) {
        authInfo = await r.json();
        if (authInfo.authenticated) auth.cookie = true;
      }
    } catch { /* fallback to login screen */ }
    if (!auth.cookie) { showAuth(false); return; }
  }
  // The cookie session was only established by the /api/auth/status check
  // above, after setupComposers() already ran connectPendingSends() with no
  // session: reconnect now so the composers get a connection prefix.
  void connectPendingSends();
  $('#needs-list').replaceChildren(loadingEl('Loading your desk…'));
  applyRoute();
  poll();
}

boot();
