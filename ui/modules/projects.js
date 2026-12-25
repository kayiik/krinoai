import { act, api, desk, enc, h, normPath, pollSoon, projectList, wsName } from './core.js';

// The one seam over Krino's project identities (#84, #86). A project is an identity; a folder project
// is an identity linked to its folder, a logical project is an identity with no folder of its own and
// a private workspace Krino makes for it, once, on first use. Every screen that lists, makes, renames
// or opens a project goes through here, so there is no second project system and no second folder
// for a logical project. The server owns every rule; this file asks and shows the answer.

const cache = { list: null, at: 0, loading: false };
const listeners = new Set();

export const onProjectsChanged = (fn) => { listeners.add(fn); };
export const projectIdentities = () => cache.list;
export const invalidateProjects = () => { cache.at = 0; };

export async function loadProjectIdentities(force = false) {
  if (cache.loading || (!force && Date.now() - cache.at < 5000)) return cache.list;
  cache.loading = true;
  try { cache.list = (await api('GET', '/api/project-identities')).projects || []; } catch { cache.list ||= []; }
  cache.loading = false;
  cache.at = Date.now();
  listeners.forEach((fn) => fn());
  return cache.list;
}

const isManaged = (workspaceId) => (desk().workspaces || []).some((w) => w.id === workspaceId && w.managed);

// The link a project runs in: its private workspace when it has one, else its first folder.
export function workspaceLink(project) {
  const own = (project.links || []).filter((l) => l.workspace_id != null);
  return own.find((l) => isManaged(l.workspace_id)) || own[0] || null;
}

// One shape for every consumer. `ws` is the workspace id (null until a logical project is first opened).
export function projectEntry(project) {
  const link = workspaceLink(project);
  return { key: project.id, id: project.id, name: project.name, ws: link?.workspace_id ?? null, path: link?.path || '',
    logical: !link || isManaged(link.workspace_id), project };
}

// Every project a person can pick, by name: identities when they are loaded, else the desk's folders.
export function projectChoices() {
  if (cache.list?.length) return cache.list.map(projectEntry);
  return projectList().map((w) => ({ key: String(w.id), id: null, name: w.name || wsName(w.path), ws: w.id, path: w.path, logical: !!w.managed, project: null }));
}

export const identityAt = (path) => (cache.list || []).find((p) => (p.links || []).some((l) => l.path && normPath(l.path) === normPath(path))) || null;
export const projectName = (path) => identityAt(path)?.name || wsName(path);
export const projectHref = (ws) => `#/projects/${enc(ws)}`;

// The durable objective a manager stated for the project (the identity's, never the workspace's `about`).
export const objectiveOf = ({ id = null, ws = null }) =>
  ((cache.list || []).find((p) => (id ? p.id === id : (p.links || []).some((l) => l.workspace_id === ws))) || {}).objective || '';

export const objectiveEl = (target) => {
  const text = objectiveOf(target);
  return text ? h('p', { class: 'project-objective', 'data-project-objective': '' }, text) : null;
};

async function identityOfWorkspace(ws) {
  const find = () => (cache.list || []).find((p) => (p.links || []).some((l) => l.workspace_id === ws));
  return find() || (await loadProjectIdentities(true), find());
}

// The workspace a project works in. A logical project gets its private one now, the same one every time.
export async function ensureWorkspace(entry) {
  if (entry.ws != null) return entry.ws;
  if (!entry.id) throw new Error('There is no project to use here.');
  const out = await api('POST', `/api/project-identities/${enc(entry.id)}/workspace`, {});
  invalidateProjects();
  return out.workspace_id;
}

// Create a logical project (no folder picker): the identity, then its private workspace.
export async function createProject(name, objective = '') {
  const made = (await api('POST', '/api/project-identities', { name, objective })).project;
  const ws = (await api('POST', `/api/project-identities/${enc(made.id)}/workspace`, {})).workspace_id;
  invalidateProjects();
  await loadProjectIdentities(true);
  return { ...projectEntry({ ...made, links: made.links || [] }), ws, name: made.name };
}

// Rename by identity id, or by workspace id when only the project screen's id is in hand.
export async function renameProject({ id = null, ws = null }, name, objective) {
  const target = id || (ws != null ? (await identityOfWorkspace(ws))?.id : null);
  if (!target) throw new Error('This project cannot be renamed here.');
  const out = await api('POST', `/api/project-identities/${enc(target)}`, objective == null ? { name } : { name, objective });
  invalidateProjects();
  await loadProjectIdentities(true);
  return out;
}

export async function openProject(entry) {
  const ws = await ensureWorkspace(entry);
  location.hash = projectHref(ws);
  pollSoon();
}

// A "Rename" button that opens a one-field form in place. Only for projects the server can rename.
export function renameControl(target, current, done) {
  const box = h('span', { class: 'project-rename', 'data-project-rename': '' });
  const hide = () => box.replaceChildren(h('button', { type: 'button', class: 'btn btn-sm btn-ghost', 'data-project-rename-open': '', onclick: show }, 'Edit'));
  function show() {
    const input = h('input', { type: 'text', name: 'name', value: current, maxlength: '120', autocomplete: 'off', required: true, 'aria-label': 'Project name' });
    const goal = h('input', { type: 'text', name: 'objective', value: objectiveOf(target), maxlength: '2000', autocomplete: 'off', placeholder: 'What is this project for?', 'aria-label': 'Project objective' });
    const save = h('button', { type: 'submit', class: 'btn btn-sm btn-primary' }, 'Save');
    const form = h('form', { class: 'project-rename-form', 'data-project-rename-form': '', onsubmit: async (e) => {
      e.preventDefault();
      const name = input.value.trim();
      if (!name) return;
      const objective = goal.value.trim();
      if (name === current && objective === objectiveOf(target)) { hide(); return; }
      const out = await act(save, () => renameProject(target, name, objective), 'Project saved');
      if (out) { hide(); done?.(out.project); }
    } }, input, goal, save, h('button', { type: 'button', class: 'btn btn-sm btn-ghost', onclick: hide }, 'Cancel'));
    box.replaceChildren(form);
    input.focus();
    input.select();
  }
  hide();
  return box;
}
