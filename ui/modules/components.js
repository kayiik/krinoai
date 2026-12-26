// Shared presentation components: status pill, list row, disclosure and page header.
// They only build elements; every caller decides which state a thing is in.
import { details, h } from './core.js';
import { STATUS, refusalSentence } from './copy.js';

// A status pill. `kind` is a STATUS key; the visible word always comes from the vocabulary.
export function statusPill(kind, attrs = {}) {
  const key = STATUS[kind] ? kind : 'planned';
  const { class: extra, ...rest } = attrs;
  return h('span', { ...rest, class: `pill pill-${key}${extra ? ` ${extra}` : ''}`, 'data-status': key }, STATUS[key]);
}

export function statusDot(kind, attrs = {}) {
  const key = STATUS[kind] ? kind : 'planned';
  return h('span', { ...attrs, class: `sdot sdot-${key}`, 'data-status': key, role: 'img', 'aria-label': STATUS[key] });
}

// A list row: status dot, title, an optional one-line preview, and quiet metadata on the right.
export function listRow({ status, title, href, preview, meta, attrs = {}, tag = 'li' }) {
  const { class: extra, ...rest } = attrs;
  const heading = href ? h('a', { class: 'row-title', href }, title) : h('span', { class: 'row-title' }, title);
  return h(tag, { ...rest, class: `list-row${extra ? ` ${extra}` : ''}` },
    status ? statusDot(status) : null,
    h('div', { class: 'row-body' }, heading, preview ? h('p', { class: 'row-preview' }, preview) : null),
    meta ? h('span', { class: 'row-meta' }, meta) : null);
}

// "Details": closed unless this person opened it, and a repaint keeps whatever they chose.
export function disclosure(key, summary, body, cls = '') {
  return details(key, false, `disclosure${cls ? ` ${cls}` : ''}`, summary, body);
}

// The page header: title, an optional one-line subtitle, and the page actions on the right.
export function pageHead({ title, sub, actions }) {
  return h('div', { class: 'page-head' },
    h('div', { class: 'grow' }, h('h1', null, title), sub ? h('p', { class: 'page-sub' }, sub) : null),
    actions ? h('div', { class: 'page-actions' }, actions) : null);
}

// A refusal in plain words. The sentence is what the person reads; the code and the server's own message sit under Details.
export function refusalNotice(err, key = 'refusal') {
  const code = err?.code || 'unknown';
  return h('div', { class: 'hint hint-warn refusal', role: 'alert', 'data-refusal': code },
    h('p', { 'data-refusal-text': '' }, refusalSentence(err)),
    disclosure(`${key}:${code}`, 'Details', h('div', { class: 'stack' },
      h('p', { class: 'hint' }, 'Code: ', h('code', { 'data-refusal-code': '' }, code)),
      err?.message ? h('p', { class: 'hint' }, err.message) : null)));
}
