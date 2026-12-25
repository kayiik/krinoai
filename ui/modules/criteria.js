import { $, $$, act, api, auth, enc, h, timeEl, toast } from './core.js';

export function readCriteria(trim = true) {
  const value = (field) => trim ? field.value.trim() : field.value;
  return $$('#nw-criteria .criterion-row').map((row) => ({
    id: value($('input', row)), text: value($('textarea', row)),
  }));
}

export function editCriteria(criteria, managed, save) {
  const rows = $('#nw-criteria');
  const add = $('#nw-add-criterion');
  rows.parentElement.hidden = managed;
  rows.replaceChildren();
  const append = ({ id, text }) => {
    const code = h('input', { value: id, maxlength: 100, 'aria-label': 'Criterion ID', required: true });
    const outcome = h('textarea', { value: text, rows: 2, maxlength: 2000, required: true,
      'aria-label': 'Measurable outcome', placeholder: 'All three parser regression tests pass' });
    const remove = h('button', { type: 'button', class: 'btn btn-sm', onclick: () => {
      row.remove();
      save();
      add.focus();
    } }, 'Remove');
    const row = h('div', { class: 'criterion-row' }, code, outcome, remove);
    rows.append(row);
    return outcome;
  };
  for (const criterion of criteria || []) append(criterion);
  add.onclick = () => {
    const used = new Set(readCriteria().map((c) => c.id));
    let i = 1;
    while (used.has('C' + i)) i++;
    append({ id: 'C' + i, text: '' }).focus();
    save();
  };
}

function evidenceButton(pin, artifact) {
  const name = artifact?.name || pin.artifact_id;
  return h('button', { type: 'button', class: 'linkish', title: artifact?.sha256 || pin.artifact_id,
    onclick: async (e) => {
      const blob = await act(e.currentTarget, () => api('GET', '/api/artifacts/' + enc(pin.artifact_id), undefined, { binary: true }));
      if (!blob) return;
      const url = URL.createObjectURL(blob);
      h('a', { href: url, download: name }).click();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
    },
  }, 'Download ' + name + ' · v' + pin.version);
}

function uploadEvidence(task, refresh) {
  const file = h('input', { type: 'file', 'aria-label': 'Evidence file' });
  const upload = h('button', { type: 'button', class: 'btn btn-sm', onclick: async () => {
    const chosen = file.files[0];
    if (!chosen?.size) { toast('Choose a nonempty file.', 'error'); return; }
    const generation = auth.generation;
    const reader = new FileReader();
    const saved = await act(upload, async () => {
      const data = await new Promise((resolve, reject) => {
        reader.onload = () => resolve(reader.result);
        reader.onerror = () => reject(reader.error);
        reader.readAsDataURL(chosen);
      });
      if (generation !== auth.generation) return;
      return api('POST', '/api/artifacts', { task_id: task.id, workspace: task.workspace,
        name: chosen.name, kind: 'report', mime: 'application/octet-stream', content_base64: data.split(',')[1] });
    }, 'Evidence attached');
    if (saved) refresh();
  } }, 'Attach evidence');
  return h('div', { class: 'inline-form' }, file, upload);
}

const resultLabel = (result) => result === 'achieved' ? 'Achieved' : 'Not achieved';

// Keep results and pins separate until the operator explicitly records the verdict.
export function criterionPanel(task, detail, choices, refresh) {
  const latest = task.latest_verdict;
  const editable = task.status === 'done' && !task.acceptance?.accepted && !task.workflow_step_run_id && detail;
  const artifacts = detail?.evidence || [];
  const pinFor = (a) => ({ artifact_id: a.id, version: String(a.version_no) });
  const rows = [];
  const box = h('div', { class: 'stack' });
  if (latest) {
    const label = !task.acceptance?.accepted && latest.verdict === 'achieved' ? 'Previous verdict' : 'Latest verdict';
    box.append(h('p', { class: 'hint' }, label + ' · ' + resultLabel(latest.verdict) + ' · ' + latest.evaluator + ' · ', timeEl(latest.decided_at)));
  }
  const submit = h('button', { type: 'button', class: 'btn btn-primary btn-sm', disabled: true }, 'Record verdict');
  const update = () => {
    for (const { id, result, select } of rows) choices.set(id, { result: result.value, artifact: select.value });
    submit.disabled = rows.some(({ result, select }) => !result.value || (result.value === 'achieved' && !select.value));
    submit.textContent = !submit.disabled && rows.every(({ result }) => result.value === 'achieved') ? 'Accept mission' : 'Record verdict';
  };
  for (const { id, text } of task.criteria) {
    const previous = latest?.per_criterion?.find((r) => r.criterion_id === id);
    const pins = latest?.evidence_artifact_versions?.filter((a) => a.criterion_id === id) || [];
    const card = h('div', { class: 'criterion-card stack' },
      h('p', null, h('strong', null, id), ' · ', text),
      previous ? h('p', { class: 'hint' }, resultLabel(previous.result), pins.length ? null : ' · No evidence') : null,
      pins.map((pin) => evidenceButton(pin, artifacts.find((a) => a.id === pin.artifact_id))));
    box.append(card);
    if (!editable) continue;
    const result = h('select', { 'aria-label': 'Verdict for ' + id, onchange: update },
      h('option', { value: '' }, 'Choose verdict'), h('option', { value: 'achieved' }, 'Achieved'),
      h('option', { value: 'not_achieved' }, 'Not achieved'));
    const preview = h('div', { class: 'hint' });
    const select = h('select', { 'aria-label': 'Evidence for ' + id, onchange: () => {
      const a = artifacts.find((item) => item.id === select.value);
      preview.replaceChildren(...(a ? [evidenceButton(pinFor(a), a), h('p', { class: 'mono' }, 'SHA-256 ' + a.sha256)] : []));
      update();
    } }, h('option', { value: '' }, 'Choose evidence'),
    artifacts.map((a) => h('option', { value: a.id }, a.name + ' · v' + a.version_no + ' · ' + a.id)));
    const prior = choices.get(id);
    if (prior) {
      result.value = prior.result;
      if (prior.artifact && artifacts.some((a) => a.id === prior.artifact)) {
        select.value = prior.artifact;
        select.dispatchEvent(new Event('change'));
      }
    }
    card.append(h('div', { class: 'field-row' }, result, select), preview);
    rows.push({ id, select, result });
  }
  if (editable) {
    update();
    box.append(h('p', { class: 'hint' }, 'Each achieved criterion needs a file from this mission or a linked workflow.'),
      uploadEvidence(task, refresh), submit);
    submit.addEventListener('click', async () => {
      const per_criterion = rows.map(({ id, result, select }) => ({
        criterion_id: id, result: result.value,
        evidence: artifacts.filter((a) => a.id === select.value).map(pinFor),
      }));
      const achieved = per_criterion.every((r) => r.result === 'achieved');
      const saved = await act(submit, () => api('POST', '/api/missions/' + enc(task.id) + '/verdict',
        { verdict: achieved ? 'achieved' : 'not_achieved', per_criterion }), achieved ? 'Mission accepted' : 'Verdict recorded');
      if (saved) refresh();
    });
  }
  return box;
}
