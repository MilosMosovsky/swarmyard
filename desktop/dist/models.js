'use strict';

// Config's catalog, entry lists and picker. Like swarm.js this script loads
// before popup.js and only uses its shared controls at render time.
// Optional arrays can be absent, null, or contain missing records. Keep
// unknown effort values intact when a neighboring row is edited.
function editorConfig(config) {
  if (!config || config.error) return config;
  const items = rows => (rows || []).filter(Boolean);
  const entries = rows => items(rows).filter(e => e.model)
    .map(e => ({ model: e.model, effort: e.effort || 'auto', ...(e.prioritize && { prioritize: true }) }));
  return {
    ...config,
    providers: items(config.providers),
    models: items(config.models).map(m => ({ ...m, efforts: items(m.efforts), used_by: items(m.used_by) })),
    suggested_models: items(config.suggested_models),
    levels: items(config.levels).map(l => ({ ...l, entries: entries(l.entries) })),
    kinds: items(config.kinds).map(t => ({ ...t,
      pinned: items(t.pinned).map(p => ({ ...p, models: entries(p.models) })),
    })),
    advisor: config.advisor && { ...config.advisor,
      normal: entries(config.advisor.normal), last_resort: entries(config.advisor.last_resort),
    },
    chooser: config.chooser && { ...config.chooser, options: items(config.chooser.options) },
  };
}

function findModel(config, id) {
  return config?.models?.find(m => m?.id === id);
}

function levelEntries(config, tier) {
  return config?.levels?.find(l => l?.level === tier)?.entries || [];
}

// A provider whose CLI is not on this Mac is not shown anywhere. Its models stay
// in the lists that are saved, so they are back when the CLI is.
function isHere(config, provider) {
  return !config?.providers?.some(p => p.name === provider && p.installed === false);
}

function shown(config, pick) {
  const model = findModel(config, pick.model);
  return !model || isHere(config, model.provider);
}

function canWork(config, pick) {
  const model = findModel(config, pick.model);
  return model && model.use !== 'on_request' &&
    !config.providers?.some(p => p.name === model.provider && p.enabled === false);
}

function effortName(value) {
  return ['auto', 'low', 'medium', 'high', 'xhigh', 'max'].includes(value) ? label(value) : value;
}

// The effort of an entry, or nothing for a model that has no choice of it.
function entryEffort(config, pick) {
  const effort = pick.effort || 'auto';
  return findModel(config, pick.model)?.efforts?.length || effort !== 'auto' ? effortName(effort) : '';
}

function entryName(config, pick) {
  const name = findModel(config, pick.model)?.name || pick.model;
  return [name, entryEffort(config, pick)].filter(Boolean).join(' · ');
}

// A row says only what is special about a model. How much is left is on Usage.
function modelIdentity(model) {
  const name = model.label || model.name || model.id || model.cli_model_id;
  const detail = group('detail');
  const known = providers.includes(model.provider);
  if (model.provider && !known) detail.append(el('span', '', label(model.provider)));
  if (model.use === 'on_request') detail.append(el('span', '', 'Only when I ask'));
  else if (!model.provider) detail.append('Not configured');
  else if (snapshot.config?.providers?.some(p => p.name === model.provider && p.enabled === false)) detail.append(el('span', '', 'Off'));
  const id = group('identity', el('span', 'model-label', name));
  if (detail.hasChildNodes()) id.append(detail);
  const row = group('model-name', id);
  row.title = [name, model.cli_model_id].filter(Boolean).join(' · ');
  if (known) {
    const logo = providerLogo(model.provider);
    logo.alt = label(model.provider);
    row.prepend(logo);
  }
  return row;
}

// The picker refers to the page underneath it. Re-read that page's list
// from each snapshot, never from an array saved when the picker opened.
function entriesFor(config, page, slot) {
  if (page.page === 'level') return levelEntries(config, slot);
  if (page.page === 'advisor') return config?.advisor?.[slot] || [];
  if (page.page === 'add') return page.draft.models;
  return ownList(config?.kinds?.find(t => t.kind === page.kind), slot) || [];
}

function advisorLists(config) {
  const { normal, last_resort } = config?.advisor || {};
  return { normal: normal || [], last_resort: last_resort || [] };
}

function otherList(slot) {
  return slot === 'normal' ? 'last_resort' : 'normal';
}

function unchanged(before, now) {
  if (JSON.stringify(before) === JSON.stringify(now)) return true;
  rejectHere('These settings changed elsewhere. Check them and try again.');
  return false;
}

// A set operation replaces a whole list. Don't clobber another edit while
// a native effort menu was open, including one to the other advisor list.
function changeList(config, slot, entries, focus, moved) {
  const picking = at.page === 'pick';
  const page = picking ? trail.at(-1) : at;
  const read = c => page.page === 'advisor' ? advisorLists(c) : entriesFor(c, page, slot);
  if (!unchanged(read(config), read(snapshot.config))) return;
  const done = () => {
    if (picking) leave();
    if (page.page !== 'add') page.own = undefined;
  };
  if (page.page === 'add') {
    page.draft.models = entries;
    page.modelError = '';
    done();
    render(focus, picking ? page.top : main.scrollTop);
    revealControl();
    return;
  }
  let edit;
  if (page.page === 'level') edit = { op: 'set_level', level: slot, entries };
  else if (page.page === 'advisor') {
    edit = { op: 'set_advisors', ...advisorLists(config), [slot]: entries };
    const other = otherList(slot);
    if (moved) edit[other] = [...edit[other], moved];
  } else edit = { op: 'set_pins', kind: page.kind, difficulty: slot, models: entries };
  save([edit], { focus, done });
}

function rowKey(slot, pick, action = 'effort') {
  return action + '-' + JSON.stringify([slot, pick.model, pick.effort]);
}

function availableEfforts(model, entries) {
  const used = entries.filter(e => e.model === model.id).map(e => e.effort || 'auto');
  return [...new Set(['auto', ...model.efforts || []])].filter(e => e && !used.includes(e));
}

// The same identity, effort and actions in the picker and in every list.
// Only task lists have an order. A model without efforts still has an
// entry carrying 'auto' on the wire, but no meaningless one-item menu.
function entryRow(config, slot, entries, pick, index, available) {
  const picking = index == null;
  const model = findModel(config, pick.model) || { id: pick.model };
  const page = picking ? trail.at(-1) : at;
  const ordered = ['task', 'add', 'rating'].includes(page.page);
  const name = model.name || model.id;
  const row = group('row item picked');
  row.dataset.entry = JSON.stringify([slot, pick.model]);
  const visible = entries.map((_, i) => i).filter(i => shown(config, entries[i]));
  const place = visible.indexOf(index);
  if (!picking && ordered) row.append(el('span', 'ordinal', place + 1));
  const identity = modelIdentity(model);
  row.append(identity);
  const tasks = page.page !== 'advisor'; // who is asked for advice has no such choice
  if (pick.prioritize && tasks) identity.querySelector('.identity').append(el('span', 'first', 'Prioritized'));
  const key = action => picking ? action + '-pick-' + pick.model : rowKey(slot, pick, action);
  const effort = pick.effort || 'auto';
  const values = available || availableEfforts(model, entries.filter((_, i) => i !== index));
  if (!values.includes(effort)) values.push(effort); // keep unrecognized saved efforts visible
  if (model.efforts?.length || effort !== 'auto') {
    const menu = select(key('effort'), name + ' effort', values.map(v => [v, effortName(v)]), effort, value => {
      if (picking) {
        at.efforts.set(model.id, value);
        menu.title = effortName(value);
      } else {
        const updated = { ...pick, effort: value };
        changeList(config, slot, entries.map((p, i) => i === index ? updated : p), rowKey(slot, updated));
      }
    });
    menu.title = effortName(effort);
    row.append(menu);
  } else row.append(el('span', 'fixed', 'No effort setting'));
  if (picking) {
    row.append(rowAction(key('add'), 'add', 'Add ' + name, () => {
      const entry = { model: pick.model, effort: at.efforts.get(model.id) || effort };
      changeList(config, slot, [...entries, entry], model.efforts?.length ? rowKey(slot, entry) : 'add-' + slot);
    }));
    return row;
  }
  if (tasks) {
    const on = !!pick.prioritize;
    const first = rowAction(key('first'), 'star', 'Prioritize ' + name, () => {
      const updated = { model: pick.model, effort: pick.effort };
      if (!on) updated.prioritize = true;
      changeList(config, slot, entries.map((p, i) => i === index ? updated : p), key('first'));
    });
    first.title = on ? 'Prioritized. Click to choose by pace again' : 'Prioritize: use it even ahead of pace';
    first.setAttribute('aria-pressed', String(on));
    row.append(first);
  }
  const rest = entries.filter((_, i) => i !== index);
  if (ordered && visible.length > 1) {
    for (const delta of [-1, 1]) {
      const target = visible[place + delta];
      const direction = delta < 0 ? 'up' : 'down';
      const move = rowAction(key(direction), direction, 'Move ' + name + ' ' + direction, () => {
        const next = [...entries];
        [next[index], next[target]] = [next[target], next[index]];
        const action = target === visible[0] ? 'down' : target === visible.at(-1) ? 'up' : direction;
        changeList(config, slot, next, key(action));
      });
      move.disabled = target === undefined;
      row.append(move);
    }
  }
  if (page.page === 'advisor') {
    const other = otherList(slot);
    const target = slot === 'normal' ? 'Last resort' : 'Ask first';
    const move = button(key('move'), 'link transfer', target, () =>
      changeList(config, slot, rest, rowKey(other, pick, 'move'), pick));
    move.prepend(icon(slot === 'normal' ? 'down' : 'up'));
    move.setAttribute('aria-label', 'Move ' + name + ' to ' + target);
    identity.querySelector('.identity').append(move);
  }
  // Choosing a level (or Same as above) ends the last saved task pin.
  if (!ordered || rest.length || page.page === 'add') {
    const next = entries[visible[place + 1] ?? visible[place - 1]];
    const focus = next && (!ordered || rest.length > 1) ? rowKey(slot, next, 'remove') : 'add-' + slot;
    row.append(rowAction(key('remove'), 'remove', 'Remove ' + entryName(config, pick), () =>
      changeList(config, slot, rest, focus)));
  }
  return row;
}

const autoHint = 'Auto matches effort to the difficulty of the task.';
const firstHint = 'The star prioritizes a model: it goes first even when it’s used too fast, until its quota is used up.';

function listEditor(config, slot, title, head) {
  const entries = entriesFor(config, at, slot);
  const add = addLink('add-' + slot, 'Add model', () => {
    if (at.page === 'level' && !config.models.length) return openNewModel();
    openPage({ page: 'pick', slot, efforts: new Map() });
  });
  add.setAttribute('aria-label', 'Add model' + (title ? ' to ' + title : ''));
  const box = group('editor');
  if (head) head.append(add);
  else if (title) box.append(group('row editor-head', el('h3', '', title), add));
  for (const [i, entry] of entries.entries()) {
    if (shown(config, entry)) box.append(entryRow(config, slot, entries, entry, i));
  }
  if (entries.length && !entries.some(e => shown(config, e))) box.append(hint('None of the models chosen here are installed on this Mac.'));
  if (at.page !== 'advisor' && entries.some(e => shown(config, e))) box.append(hint(firstHint));
  if (!title) {
    if (!head) {
      add.classList.add('more');
      box.append(add);
    }
    if (entries.some(e => shown(config, e) && findModel(config, e.model)?.efforts?.length)) box.append(hint(autoHint));
  }
  content.append(box);
}

function renderLevel(config, tier, head) {
  content.append(hint(levelRule(config, tier)));
  listEditor(config, tier, null, head);
}

// Search the same fields in the catalog, suggestions and entry picker.
// Filter rows in place so typing and native menus survive the change.
function modelRows(rows, empty, classes = 'list') {
  if (!rows.length) {
    content.append(hint(empty));
    return;
  }
  const box = group(classes, ...rows.map(r => r.row));
  if (rows.length > 7 || at.search) {
    const field = el('input', 'search');
    field.type = 'search';
    field.dataset.key = 'search';
    field.placeholder = 'Find a model';
    field.setAttribute('aria-label', field.placeholder);
    field.value = at.search || '';
    const none = hint('No matching models.');
    const filter = () => {
      at.search = field.value;
      const query = at.search.trim().toLowerCase();
      for (const { row, model } of rows) {
        row.hidden = ![model.name, model.provider, model.cli_model_id].some(value => value?.toLowerCase().includes(query));
      }
      none.hidden = rows.some(r => !r.row.hidden);
      box.hidden = !none.hidden;
    };
    filter();
    field.addEventListener('input', () => { filter(); resize(); });
    content.append(field, none);
  }
  content.append(box);
}

function catalog(config) {
  return [...config.models || []].filter(m => m?.id && isHere(config, m.provider)).sort((a, b) =>
    alphabet.compare(a.name || a.id, b.name || b.id));
}

function renderPicker(config, head) {
  const page = trail.at(-1);
  const slot = at.slot;
  const entries = entriesFor(config, page, slot);
  const advisors = page.page === 'advisor';
  const taken = advisors ? [...entries, ...entriesFor(config, page, otherList(slot))] : entries;
  const rows = [];
  for (const model of catalog(config)) {
    if (!advisors && model.use === 'on_request') continue;
    if (page.page !== 'level' && taken.some(p => p.model === model.id)) continue;
    const available = availableEfforts(model, entries);
    if (!available.length) continue;
    const saved = at.efforts.get(model.id);
    const pick = { model: model.id, effort: available.includes(saved) ? saved : available[0] };
    at.efforts.set(model.id, pick.effort);
    rows.push({ model, row: entryRow(config, slot, entries, pick, null, available) });
  }
  head.append(addLink('new-model', 'New model', openNewModel));
  if (rows.some(r => r.model.efforts?.length)) content.append(hint(advisors ? advisorAutoHint : autoHint));
  let empty = 'No models yet. Add one to get started.';
  if (config.models?.length) empty = advisors ? 'All models are already in your advisor lists.'
    : 'No other models available for tasks.';
  modelRows(rows, empty, 'editor');
}

function renderModels(config, head) {
  head.append(addLink('new-model', 'Add model', openNewModel));
  modelRows(catalog(config).map(model => {
    const row = button('model-' + model.id, 'line', '', () => openModel(model, true));
    row.append(modelIdentity(model), icon('next'));
    return { row, model };
  }), 'No models yet. Add one to get started.');
}

function openNewModel() {
  const tier = at.page === 'level' ? at.tier
    : at.page === 'pick' && trail.at(-1).page === 'level' ? at.slot : '';
  if (snapshot.config.suggested_models?.length) openPage({ page: 'suggestions', tier });
  else openModel({}, false, tier);
}

function renderSuggestions(config, head) {
  head.append(button('manual', 'link', 'Enter manually', () => openModel({}, false, at.tier)));
  content.append(el('h3', 'section-title', 'Suggested models'));
  modelRows((config.suggested_models || []).filter(m => m && isHere(config, m.provider)).map(model => {
    const row = button('suggest-' + model.provider + '-' + model.cli_model_id, 'line', '', () =>
      openModel(model, false, at.tier));
    const text = el('span', 'identity', model.name || model.cli_model_id);
    text.append(el('span', 'detail', list([label(model.provider), model.cli_model_id].filter(Boolean), '·')));
    if (providers.includes(model.provider)) row.append(providerLogo(model.provider));
    row.append(text, icon('next'));
    return { row, model };
  }), 'No suggestions left. Enter the model details manually.');
}

function providerOptions(config) {
  return [...new Set([...(config.providers || []).map(p => p.name),
    ...(config.models || []).map(m => m.provider),
    ...(config.suggested_models || []).map(m => m.provider)].filter(p => p && isHere(config, p)))];
}

function openModel(model, editing, tier = '') {
  const provider = model.provider || providerOptions(snapshot.config)[0] || '';
  const draft = { provider, name: model.name || '', cli_model_id: model.cli_model_id || '',
    efforts: (model.efforts || []).join(', '), quotas: model.quotas || null,
    use: model.use || 'tasks', tier };
  openPage({ page: 'model', original: editing ? model : null, draft, start: editing ? 'title' : 'name' });
}

function usageNames(refs) {
  const names = new Set();
  for (const ref of refs) {
    if (ref.startsWith('level:')) names.add(label(ref.slice(6)));
    else if (ref.startsWith('task:')) names.add(taskName(ref.slice(5)));
    else names.add(ref === 'advisor' ? 'Advisor' : ref === 'chooser' ? 'Pacer AI' : ref);
  }
  return [...names];
}

function modelField(key, title, help) {
  const field = el('input');
  field.id = 'model-' + key;
  field.dataset.key = key;
  field.value = at.draft[key];
  field.spellcheck = false;
  field.autocomplete = 'off';
  field.required = key !== 'efforts';
  field.addEventListener('input', () => {
    at.draft[key] = field.value;
    clearIssue(at.issue?.key === 'save-model' ? 'save-model' : key);
  });
  field.addEventListener('keydown', event => {
    if (event.key === 'Enter' && !event.isComposing && !event.repeat) saveModel();
  });
  const caption = el('label', '', title);
  caption.htmlFor = field.id;
  const box = group('task-field', group('row', caption), field);
  if (help) {
    const text = el('p', 'field-hint', help);
    if (key === 'efforts' && at.original?.used_by.length) {
      const explain = () => {
        const choices = parseEfforts(field.value);
        const removed = at.original.efforts.some(e => !choices.includes(e));
        text.textContent = removed ? 'Lists using a removed effort will switch to Auto.' : help;
      };
      field.addEventListener('input', explain);
      explain();
    }
    text.id = field.id + '-hint';
    field.setAttribute('aria-describedby', text.id);
    box.append(text);
  }
  return box;
}

function modelSetting(title, control) {
  return group('row item model-setting', el('span', 'identity', title), control);
}

function renderQuotas(config, model) {
  const draft = at.draft;
  const provider = config.providers?.find(p => p.name === draft.provider);
  const choices = model?.quota_choices || provider?.quota_choices ||
    config.models?.find(m => m.provider === draft.provider && m.quota_choices?.length)?.quota_choices;
  const options = [...new Set(choices || [])];
  if (options.length < 2) return;
  const box = group('quotas', el('h3', '', 'Counts against'));
  for (const quota of options) {
    const check = el('input');
    check.type = 'checkbox';
    check.dataset.key = 'quota-' + quota;
    check.checked = !!(draft.quotas || provider?.default_quotas)?.includes(quota);
    check.addEventListener('change', () => {
      const current = new Set(draft.quotas || provider?.default_quotas);
      if (check.checked) current.add(quota);
      else current.delete(quota);
      draft.quotas = [...current];
    });
    const caption = el('label');
    caption.append(check, label(quota));
    box.append(caption);
  }
  box.append(el('p', 'field-hint', provider?.default_quotas?.length
    ? 'If none selected, uses ' + list(provider.default_quotas.map(label)) + '.' : 'Leave unchecked for the provider default.'));
  content.append(box);
}

function allowTasks(confirm) {
  at.allow = confirm;
  at.confirming = false;
  delete at.issue;
  render(confirm ? 'cancel-allow' : 'on-request');
  revealControl();
}

function renderModelUse(model) {
  const draft = at.draft;
  if (model && !draft.useChanged) draft.use = model.use || 'tasks';
  const limited = draft.use === 'on_request';
  const title = 'Only when I ask';
  const control = toggle('on-request', title, limited, () => {
    if (limited && model?.use === 'on_request') return allowTasks(!at.allow);
    draft.use = limited ? 'tasks' : 'on_request';
    draft.useChanged = true;
    at.confirming = false;
    render('on-request');
    content.querySelector('.use-impact')?.scrollIntoView({ block: 'nearest' });
  });
  const text = el('span', 'identity', title);
  text.append(el('span', 'detail', 'Exclude this model from task assignments.'));
  content.append(group('row item', text, control));
  if (at.allow) {
    content.append(group('confirm-use', el('h3', '', 'Let the pacer assign tasks to this model?'),
      group('row', button('cancel-allow', 'link', 'Cancel', () => allowTasks(false)),
        button('allow', 'primary', 'Allow tasks', () =>
          save([{ op: 'edit_model', model: model.id, use: 'tasks' }], {
            focus: 'on-request', done: () => { draft.useChanged = false; at.allow = false; },
          })))));
  }
  if (!model && !limited) content.append(modelSetting('Add to level',
    select('level', 'Add to level', [['', 'Choose later'], ...tiers.map(t => [t, label(t) + ' · Auto'])],
      draft.tier, value => { draft.tier = value; })));
}

function renderModel(config, head) {
  const { original, draft } = at;
  const model = original && findModel(config, original.id);
  if (model?.use !== 'on_request') at.allow = false;
  if (original && !model) return content.append(hint('This model has been removed.'));
  const saveButton = button('save-model', 'primary', model ? 'Save' : 'Add model', saveModel);
  saveButton.disabled = !!(at.confirming || at.allow);
  head.append(saveButton);
  if (model) content.append(modelSetting('Provider', providerName(model.provider)));
  else {
    const options = providerOptions(config);
    if (!options.length) options.push(...providers);
    if (!draft.provider) draft.provider = options[0];
    content.append(modelSetting('Provider', select('provider', 'Provider', options.map(p => [p, label(p)]),
      draft.provider, value => {
        draft.provider = value;
        draft.quotas = null;
        render('provider');
      })));
  }
  content.append(modelField('name', 'Display name'), modelField('cli_model_id', 'Model ID'),
    modelField('efforts', 'Efforts', 'Separate efforts with commas. Leave blank if effort doesn’t apply.'));
  renderQuotas(config, model);
  renderModelUse(model);
  if (!model) return;
  const refs = model.used_by || [];
  const uses = usageNames(refs);
  if (draft.use === 'on_request' && model.use !== 'on_request') {
    const affected = usageNames(refs.filter(ref => ref.startsWith('level:') || ref.startsWith('task:')));
    const changes = [];
    if (affected.length) changes.push('removes it from ' + list(affected));
    if (refs.includes('chooser')) changes.push('turns off Pacer AI');
    if (changes.length) content.append(el('p', 'description use-impact', 'Saving ' + list(changes) + '.'));
  } else if (uses.length && !at.confirming) content.append(hint('Used in ' + list(uses) + '.'));
  const impact = uses.length ? 'Also removes it ' + list(uses.map(name => 'from ' + name)) + '. ' : '';
  renderRemoval('remove-model', 'Remove model', 'Remove “' + (model.name || model.id) + '”?',
    impact + 'You can undo this change.', () => {
      const latest = findModel(snapshot.config, model.id);
      if (!unchanged(model, latest)) return;
      const models = catalog(config);
      const index = models.indexOf(model);
      const neighbor = models[index + 1] || models[index - 1];
      save([{ op: 'remove_model', model: model.id }], { done: leave,
        focus: neighbor ? 'model-' + neighbor.id : 'new-model', text: 'Model removed' });
    });
}

function parseEfforts(text) {
  return [...new Set(text.split(',').map(s => s.trim()).filter(Boolean))];
}

function saveModel() {
  if (saving || at.confirming || at.allow) return;
  const { original, draft } = at;
  const name = draft.name.trim();
  const cli_model_id = draft.cli_model_id.trim();
  if (!name) return rejectHere('Enter a display name.', 'name');
  if (!cli_model_id) return rejectHere('Enter a model ID.', 'cli_model_id');
  const efforts = parseEfforts(draft.efforts);
  const { provider, use, tier } = draft;
  const quotas = draft.quotas?.length === 0
    ? snapshot.config.providers?.find(p => p.name === provider)?.default_quotas || null : draft.quotas;
  if (original) {
    const model = findModel(snapshot.config, original.id);
    if (!model) return render('back');
    const edit = { op: 'edit_model', model: model.id };
    for (const [field, value] of Object.entries({ name, cli_model_id, efforts, quotas })) {
      if (JSON.stringify(value) === JSON.stringify(original[field] ?? (field === 'efforts' ? [] : null))) continue;
      if (!unchanged(original[field], model[field])) return;
      edit[field] = value;
    }
    // Granting access is its own confirmed edit, never a side effect of Save.
    if (draft.useChanged && use === 'on_request' && model.use !== use) edit.use = use;
    if (Object.keys(edit).length === 2) return back();
    save([edit], { done: leave, focus: 'model-' + model.id, errorKey: 'save-model' });
  } else {
    const levels = tier && use === 'tasks' ? [{ level: tier, effort: 'auto' }] : [];
    save([{ op: 'add_model', name, provider, cli_model_id, efforts, quotas, use, levels }], {
      errorKey: 'save-model', text: 'Model added',
      done: () => {
        leave();
        if (at.page === 'suggestions') leave();
        if (at.page === 'pick' && at.slot === levels[0]?.level) leave();
        at.search = '';
      },
    });
  }
}

// --- Advisor

const advisorAutoHint = 'Auto matches effort to the difficulty of the question.';

function renderAdvisor(config) {
  const advisor = config.advisor;
  if (!advisor) return content.append(hint('Advisor is unavailable.'));
  const { enabled, automatic, who } = advisor;
  content.append(switchRow('enable-advisor', 'Allow second opinions', !!enabled,
    { op: 'set_advisor_enabled', enabled: !enabled }));
  if (!enabled) return;
  const companies = new Set((config.models || []).filter(m =>
    !config.providers?.some(p => p.name === m.provider && p.enabled === false)).map(m => m.provider));
  const single = companies.size === 1;
  const other = who !== 'any_other_model';
  const policy = select('advisor-who', 'Who can advise?', [
    ['other_company', 'Another company’s model'], ['any_other_model', 'Any other model'],
  ], who || 'other_company', value => save([{ op: 'set_advisor_who', who: value }]));
  content.append(modelSetting('Who can advise?', policy),
    hint(!companies.size ? 'No model is available to advise.'
      : other && single ? 'With one provider, nobody can advise unless you choose “Any other model”.'
      : config.models.length === 1 ? 'A model can’t advise itself. Add another model for a second opinion.'
      : other ? 'A model from another company can offer a different perspective.'
      : 'A different model can give a second opinion even with one provider.'));
  const lists = advisorLists(config);
  choices('Which models?',
    choice('automatic', symbol('frontier'), 'Automatic', 'Follow Frontier, the strongest level.', !!automatic,
      () => save([{ op: 'set_advisors_automatic' }])),
    choice('custom', symbol('own'), 'Own list', automatic ? 'Editing either list below selects this.' : 'Use any model and effort.', !automatic, () => {
      if (unchanged(lists, advisorLists(snapshot.config))) save([{ op: 'set_advisors', ...lists }]);
    }));
  listEditor(config, 'normal', 'Ask first');
  if (!lists.normal.length) content.append(hint(lists.last_resort.length ? 'Only the hardest questions can get a second opinion.' : 'No advisors yet.'));
  listEditor(config, 'last_resort', 'Last resort');
  content.append(hint('Only for ultrahard questions when every first choice is used too fast or unavailable.'));
  if ([...lists.normal, ...lists.last_resort].some(p => findModel(config, p.model)?.efforts?.length)) {
    content.append(hint(advisorAutoHint));
  }
}
