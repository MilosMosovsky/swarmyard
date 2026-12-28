'use strict';

// Config's catalog, entry lists and picker. Like swarm.js this script loads
// before popup.js and only uses its shared controls at render time.
// Optional arrays can be absent, null, or contain missing records. Keep
// unknown effort values intact when a neighboring row is edited.
function editorConfig(config) {
  if (!config || config.error) return config;
  const items = rows => (rows || []).filter(Boolean);
  const entries = rows => items(rows).filter(e => e.model)
    .map(e => ({ model: e.model, effort: e.effort || 'auto', ...(e.prioritize && { prioritize: true }), ...(e.weight && { weight: e.weight }) }));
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

// Switched off, or the CLI is gone: no work goes there.
function isOff(config, provider) {
  return !!config?.providers?.some(p => p.name === provider && p.enabled === false);
}

function shown(config, pick) {
  const model = findModel(config, pick.model);
  return !model || isHere(config, model.provider);
}

function canWork(config, pick) {
  const model = findModel(config, pick.model);
  return model && model.use !== 'on_request' && !isOff(config, model.provider);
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
  if (model.use === 'on_request') detail.append(el('span', '', 'By request only'));
  else if (!model.provider) detail.append('Not configured');
  else if (isOff(snapshot.config, model.provider)) detail.append(el('span', '', 'Off'));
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

// A list can be edited directly, through a picker, or from a row's options.
function listPage() {
  if (at.page === 'effort') return trail.at(-2);
  if (at.page === 'options' || at.page === 'pick') return trail.at(-1);
  return at;
}

// A set operation replaces a whole list. Don't clobber another edit while
// a native menu or confirmation was open, including to the other advisor list.
function changeList(config, slot, entries, focus, moved) {
  const page = listPage();
  const read = c => page.page === 'advisor' ? advisorLists(c) : entriesFor(c, page, slot);
  if (!unchanged(read(config), read(snapshot.config))) return;
  const done = () => {
    if (at.page === 'effort') leave();
    if (at !== page) leave();
    if (page.page !== 'add') page.own = undefined;
  };
  if (page.page === 'add') {
    page.draft.models = entries;
    page.modelError = '';
    done();
    render(focus, page.top);
    revealControl();
    return;
  }
  let edit;
  if (page.page === 'level') edit = { op: 'set_level', level: slot, entries };
  else if (page.page === 'advisor') {
    edit = { op: 'set_advisors', ...advisorLists(config), [slot]: entries };
    const other = otherList(slot);
    if (moved) edit[other] = [...edit[other], moved];
  } else edit = { op: 'set_pins', kind: page.kind, difficulty: slot,
    models: entries.map(({ weight, ...entry }) => entry) };
  save([edit], { focus, done });
}

function rowKey(slot, pick) {
  return 'options-' + JSON.stringify([slot, pick.model, pick.effort]);
}

function availableEfforts(model, entries) {
  const used = entries.filter(e => e.model === model.id).map(e => e.effort || 'auto');
  return [...new Set(['auto', ...model.efforts || []])].filter(e => e && !used.includes(e));
}

function modelText(name, detail) {
  const text = el('span', 'model-text', name);
  if (detail) text.append(el('span', 'model-detail', detail));
  return text;
}

function modelAction(key, text, click, value, mark = 'next') {
  const row = button(key, 'model-row', '', click);
  row.append(modelText(text));
  if (value) row.append(el('span', 'model-value', value));
  row.append(icon(mark));
  return row;
}

function entryRow(config, slot, pick) {
  const model = findModel(config, pick.model) || { id: pick.model };
  const row = button(rowKey(slot, pick), 'model-row picked', '', () =>
    openPage({ page: 'options', slot, pick }));
  row.dataset.entry = JSON.stringify([slot, pick.model]);
  const identity = modelIdentity(model);
  if (pick.prioritize && at.page !== 'advisor') {
    identity.querySelector('.identity').append(el('span', 'model-detail',
      isLocal(model.provider) ? 'First for small, read-only jobs' : 'First until its quota runs out'));
  }
  const dots = svg('svg', { viewBox: '0 0 18 18', class: 'model-dots', 'aria-hidden': true });
  for (const cx of [3, 9, 15]) dots.append(svg('circle', { cx, cy: 9, r: 1.7 }));
  row.append(identity, el('span', 'model-value', entryEffort(config, pick)), dots);
  row.title = 'Model options for ' + entryName(config, pick);
  return row;
}

// Re-resolve by identity and effort. A live refresh can reorder a list,
// replace the selected effort, or remove the model altogether.
function selectedEntry(config) {
  const { slot, pick } = at;
  const page = listPage();
  const entries = entriesFor(config, page, slot);
  const index = entries.findIndex(e => e.model === pick.model && e.effort === pick.effort);
  if (index < 0 || !shown(config, pick)) {
    content.append(hint('This model is no longer available in this list.'));
    return;
  }
  const entry = entries[index];
  const model = findModel(config, entry.model) || { id: entry.model };
  const rest = entries.filter((_, i) => i !== index);
  const efforts = availableEfforts(model, rest);
  if (!efforts.includes(entry.effort)) efforts.push(entry.effort);
  const update = updated => changeList(config, slot, entries.map((e, i) => i === index ? updated : e),
    rowKey(slot, updated));
  return { page, slot, entries, index, entry, model, rest, efforts, update };
}

function renderEffort(config) {
  const selected = selectedEntry(config);
  if (!selected) return;
  const { entry, efforts, update } = selected;
  const box = group('choices model-efforts');
  box.setAttribute('role', 'group');
  box.setAttribute('aria-label', 'Effort for ' + entryName(config, entry));
  for (const effort of efforts) {
    box.append(choice('effort-' + effort, null, effortName(effort), '', effort === entry.effort,
      () => update({ ...entry, effort })));
  }
  content.append(box);
}

function renderModelOptions(config) {
  const selected = selectedEntry(config);
  if (!selected) return;
  const { page, slot, entries, index, entry, model, rest, efforts, update } = selected;
  const name = entryName(config, entry);
  const box = group('model-options', group('model-setting model-current', modelIdentity(model)));
  if (efforts.length > 1) {
    box.append(modelAction('effort', 'Effort', () => openPage({ page: 'effort', slot, pick: entry }),
      effortName(entry.effort), 'down'));
    box.lastChild.title = page.page === 'advisor' ? advisorAutoHint : autoHint;
  } else box.append(hint(model.efforts?.length ? 'All other efforts are already in this list.' : 'No effort setting.'));
  if (page.page === 'advisor') {
    const other = otherList(slot);
    box.append(modelAction('move', 'Move to ' + (other === 'normal' ? 'Ask first' : 'Last resort'), () =>
      changeList(config, slot, rest, rowKey(other, entry), entry)));
  } else {
    const first = toggle('first', 'Use first', !!entry.prioritize, () => {
      const updated = { model: entry.model, effort: entry.effort };
      if (!entry.prioritize) updated.prioritize = true;
      update(updated);
    });
    first.setAttribute('aria-describedby', 'priority-info');
    const info = hint(isLocal(model.provider) ? 'Try this model first for small, read-only jobs.'
      : 'Use this model even when it’s over pace, until its quota runs out.');
    info.id = 'priority-info';
    box.append(modelSetting('Use first', first), info);
  }
  const visible = entries.map((_, i) => i).filter(i => shown(config, entries[i]));
  const place = visible.indexOf(index);
  const ordered = ['task', 'add', 'rating'].includes(page.page);
  if (ordered && visible.length > 1) {
    const moves = group('model-moves');
    for (const delta of [-1, 1]) {
      const target = visible[place + delta];
      const direction = delta < 0 ? 'up' : 'down';
      const move = modelAction(direction, 'Move ' + direction, () => {
        const next = [...entries];
        [next[index], next[target]] = [next[target], next[index]];
        changeList(config, slot, next, rowKey(slot, entry));
      }, '', direction);
      move.disabled = target === undefined;
      moves.append(move);
    }
    box.append(moves);
  }
  // Choosing a level (or Same as above) ends the last saved task pin.
  if (!ordered || rest.length || page.page === 'add') {
    const next = entries[visible[place + 1] ?? visible[place - 1]];
    box.append(button('remove', 'destructive model-wide', 'Remove from list', () =>
      confirmChange({
        title: 'Remove ' + name + ' from this list?',
        description: 'The model will stay in your catalog and other lists.',
        action: 'Remove from list',
        onConfirm: () => changeList(config, slot, rest, next ? rowKey(slot, next) : 'add-' + slot),
      })));
  } else box.append(hint(page.page === 'rating' ? 'Choose “Same as other jobs” to clear this list.'
    : 'Choose a level to clear this list.'));
  content.append(box);
}

const autoHint = 'Auto matches effort to the difficulty of the task.';

function listEditor(config, slot, title, head) {
  const entries = entriesFor(config, at, slot);
  const add = button('add-' + slot, 'link', 'Add model', () => {
    if (at.page === 'level' && !catalog(config).length) return openNewModel();
    openPage({ page: 'pick', slot, efforts: new Map() });
  });
  add.setAttribute('aria-label', 'Add model' + (title ? ' to ' + title : ''));
  const box = group('model-list');
  if (head) head.append(add);
  else box.append(group('model-list-head', el('h3', '', title || 'Custom order'), add));
  const visible = entries.filter(e => shown(config, e));
  for (const entry of visible) box.append(entryRow(config, slot, entry));
  if (entries.length && !visible.length) box.append(hint('None of the models chosen here are installed on this Mac.'));
  content.append(box);
}

function renderLevel(config, tier, head) {
  const title = { light: 'Fast, small tasks', standard: 'Everyday work', frontier: 'Hardest tasks' }[tier];
  content.append(group('model-level', el('h3', '', title || label(tier)), hint(levelRule(config, tier))));
  listEditor(config, tier, null, head);
  const visible = levelEntries(config, tier).filter(e => shown(config, e));
  if (!visible.length) return;
  const routing = group('model-routing', el('h3', '', 'Routing'));
  const efforts = visible.some(e => findModel(config, e.model)?.efforts?.length);
  const local = visible.some(e => isLocal(findModel(config, e.model)?.provider));
  routing.append(hint('Open a model to ' + (efforts ? 'change effort or ' : '') +
    (local ? 'give it priority. Local models only take small, read-only jobs.'
      : 'give it priority. A priority model goes first until its quota runs out.')));
  if (efforts) routing.append(hint(autoHint));
  content.append(routing);
}

// Filter in place so search focus and any chosen efforts survive edits.
function modelRows(rows, empty, placeholder, suggestions = false, help = '') {
  if (!rows.length) return content.append(hint(empty));
  const field = el('input');
  field.type = 'search';
  field.dataset.key = 'search';
  field.placeholder = placeholder;
  field.setAttribute('aria-label', placeholder);
  field.value = at.search || '';
  const search = group('model-search', field);
  const none = hint('No matching models.');
  none.setAttribute('role', 'status');
  const box = group('model-results');
  const groups = new Map();
  if (at.page === 'pick') {
    if (help) search.append(hint(help));
    box.append(...rows.map(r => r.row));
  } else {
    const glass = svg('svg', { viewBox: '0 0 18 18', class: 'glyph', 'aria-hidden': true });
    glass.append(svg('circle', { cx: 7, cy: 7, r: 5.2 }), svg('path', { d: 'M11 11l5 5' }));
    search.prepend(glass);
    for (const { model, row } of rows) {
      const provider = model.provider;
      if (!groups.has(provider)) {
        const heading = el('h3', 'model-provider', label(provider) || 'Unknown provider');
        if (providers.includes(provider)) heading.prepend(providerLogo(provider));
        const count = el('span', 'model-count');
        heading.append(count);
        const section = group('model-group', heading);
        groups.set(provider, { section, count, items: [] });
        box.append(section);
      }
      const groupInfo = groups.get(provider);
      groupInfo.section.append(row);
      groupInfo.items.push(row);
    }
  }
  const filter = () => {
    at.search = field.value;
    const query = at.search.trim().toLowerCase();
    for (const { row, model } of rows) {
      row.hidden = ![model.name, model.id, model.provider, model.cli_model_id].some(value =>
        value?.toLowerCase().includes(query));
    }
    for (const { section, count, items } of groups.values()) {
      const number = items.filter(item => !item.hidden).length;
      section.hidden = !number;
      count.textContent = number + (suggestions ? ' suggestion' : ' model') + (number === 1 ? '' : 's');
    }
    none.hidden = rows.some(r => !r.row.hidden);
    box.hidden = !none.hidden;
  };
  filter();
  field.addEventListener('input', () => { filter(); resize(); });
  content.append(search, none, box);
}

function catalog(config, advisors = false) {
  return (config.models || []).filter(m => m?.id && isHere(config, m.provider)
    && (!advisors || providerFact(m.provider)?.rank === 'main'));
}

// The native select remains the keyboard and pointer target.
function modelMenu(menu, arrow = true) {
  const value = el('span', 'model-value');
  value.setAttribute('aria-hidden', 'true');
  const sync = () => { value.textContent = menu.selectedOptions[0]?.textContent || ''; };
  sync();
  menu.addEventListener('change', sync);
  const box = group('model-menu', value, menu);
  if (arrow) box.append(icon('down'));
  return box;
}

function renderPicker(config, head) {
  const page = trail.at(-1);
  const slot = at.slot;
  const entries = entriesFor(config, page, slot);
  const advisors = page.page === 'advisor';
  const taken = advisors ? [...entries, ...entriesFor(config, page, otherList(slot))] : entries;
  const rows = [];
  for (const model of catalog(config, advisors).sort((a, b) => alphabet.compare(a.name || a.id, b.name || b.id))) {
    if (!advisors && model.use === 'on_request') continue;
    if (isLocal(model.provider)) {
      const task = config.kinds.find(t => t.kind === page.kind);
      if (page.page === 'level' ? slot !== 'light'
        : slot === 'ultrahard' || page.kind === 'image' || task?.min_tier !== 'light') continue;
    }
    if (page.page !== 'level' && taken.some(p => p.model === model.id)) continue;
    const available = availableEfforts(model, entries);
    if (!available.length) continue;
    const saved = at.efforts.get(model.id);
    const effort = available.includes(saved) ? saved : available[0];
    at.efforts.set(model.id, effort);
    const row = group('model-pick picked', modelIdentity(model));
    row.dataset.entry = JSON.stringify([slot, model.id]);
    const name = model.name || model.id;
    if (model.efforts?.length) {
      const menu = select('effort-pick-' + model.id, name + ' effort', available.map(v => [v, effortName(v)]),
        effort, value => at.efforts.set(model.id, value));
      row.append(modelMenu(menu, false));
    }
    const add = button('add-pick-' + model.id, 'model-add', '', () => {
      const entry = { model: model.id, effort: at.efforts.get(model.id) };
      changeList(config, slot, [...entries, entry], rowKey(slot, entry));
    });
    add.title = 'Add ' + name;
    add.setAttribute('aria-label', add.title);
    add.append(icon('add'));
    row.append(add);
    rows.push({ model, row });
  }
  head.append(button('new-model', 'link', 'New model', openNewModel));
  const help = rows.some(r => r.model.efforts?.length) ? (advisors ? advisorAutoHint : autoHint) : '';
  let empty = 'No models yet. Add one to get started.';
  if (config.models?.length) empty = advisors ? 'No other models available for advice.'
    : 'No other models available for tasks.';
  modelRows(rows, empty, 'Find a model', false, help);
}

function assignmentSummary(config, model) {
  if (model.use === 'on_request') return 'By request';
  const levels = tiers.filter(t => levelEntries(config, t).some(p => p.model === model.id));
  if (levels.length === tiers.length) return 'All levels';
  if (levels.length) return levels.map(label).join(', ');
  const refs = model.used_by.filter(ref => !ref.startsWith('level:'));
  if (refs.some(ref => ref.startsWith('task:'))) return 'Custom list';
  return usageNames(refs).join(', ') || 'Unassigned';
}

function renderModels(config, head) {
  head.append(button('new-model', 'link', 'Add model', openNewModel));
  modelRows(catalog(config).map(model => {
    const row = modelAction('model-' + model.id, model.name || model.id, () => openModel(model, true),
      assignmentSummary(config, model));
    row.title = model.cli_model_id || model.id;
    if (isOff(config, model.provider)) {
      row.firstChild.append(el('span', 'model-detail', 'Provider off'));
    }
    return { row, model };
  }), 'No models yet. Add one to get started.', 'Search by name, ID or provider');
}

function openNewModel() {
  const tier = at.page === 'level' ? at.tier
    : at.page === 'pick' && trail.at(-1).page === 'level' ? at.slot : '';
  const config = snapshot.config;
  if (config.suggested_models?.some(m => isHere(config, m.provider))) openPage({ page: 'suggestions', tier });
  else openModel({}, false, tier);
}

function renderSuggestions(config) {
  content.append(group('model-suggestions', el('h3', '', 'Suggested models'),
    hint('Choose a model to review its settings before adding it.')));
  modelRows((config.suggested_models || []).filter(m => m && isHere(config, m.provider)).map(model => {
    const row = button('suggest-' + model.provider + '-' + model.cli_model_id, 'model-row', '', () =>
      openModel(model, false, at.tier));
    row.append(modelText(model.name || model.cli_model_id, model.name && model.cli_model_id), icon('next'));
    return { row, model };
  }), 'No suggestions left. Enter the model details manually.', 'Search suggestions', true);
  content.append(group('model-manual', el('h3', '', 'Missing a model?'), hint('Use the model ID from your provider.'),
    button('manual', 'model-wide', 'Enter manually', () => openModel({}, false, at.tier))));
}

function providerOptions(config) {
  return [...new Set([...(config.providers || []).map(p => p.name),
    ...(config.models || []).map(m => m.provider),
    ...(config.suggested_models || []).map(m => m.provider)].filter(p => p && !isLocal(p) && isHere(config, p)))];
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
  field.placeholder = { name: 'Model name', cli_model_id: 'ID from your provider', efforts: 'Optional' }[key];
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
    if (event.key === 'Enter' && !event.isComposing && !event.repeat) {
      event.preventDefault();
      saveModel();
    }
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
      field.addEventListener('input', () => { explain(); resize(); });
      explain();
    }
    text.id = field.id + '-hint';
    field.setAttribute('aria-describedby', text.id);
    box.append(text);
  }
  return box;
}

function modelSetting(title, control, detail) {
  return group('model-setting', modelText(title, detail), control);
}

function renderQuotas(config, model, providerRow) {
  const draft = at.draft;
  const provider = config.providers?.find(p => p.name === draft.provider);
  const choices = model?.quota_choices || provider?.quota_choices ||
    config.models?.find(m => m.provider === draft.provider && m.quota_choices?.length)?.quota_choices;
  const options = [...new Set((choices || []).filter(Boolean))];
  const defaults = provider?.default_quotas || [];
  if (options.length < 2) {
    const quota = draft.quotas?.[0] || defaults[0] || options[0];
    if (quota) providerRow.querySelector('.model-text').append(el('span', 'model-detail', 'Quota · ' + label(quota)));
    return;
  }
  const box = el('fieldset', 'model-quotas');
  box.append(el('legend', '', 'Quotas to track'));
  const checks = group('model-checks');
  if (options.length === 3) checks.classList.add('compact');
  for (const quota of options) {
    const check = el('input');
    check.type = 'checkbox';
    check.dataset.key = 'quota-' + quota;
    check.checked = (draft.quotas || defaults).includes(quota);
    check.addEventListener('change', () => {
      const current = new Set(draft.quotas || defaults);
      if (check.checked) current.add(quota);
      else current.delete(quota);
      draft.quotas = [...current];
      clearIssue('save-model');
    });
    const caption = el('label');
    caption.append(check, el('span', '', label(quota)));
    checks.append(caption);
  }
  const fallback = defaults.length ? list(defaults.map(label)) + (defaults.length === 1 ? ' is the default.' : ' are the defaults.')
    : 'Leave unchecked for the provider default.';
  const info = hint('Track all that apply. ' + fallback + ' Provider limits still apply.');
  info.id = 'quota-info';
  box.setAttribute('aria-describedby', info.id);
  box.append(checks, info);
  content.append(box);
}

function renderModelUse(model) {
  const draft = at.draft;
  if (model && !draft.useChanged) draft.use = model.use || 'tasks';
  const limited = draft.use === 'on_request';
  const title = 'Only when I ask';
  const control = toggle('on-request', title, limited, () => {
    if (limited && model?.use === 'on_request') {
      return confirmChange({
        title: 'Allow automatic tasks for ' + (model.name || model.id) + '?',
        description: 'The pacer can use this model for tasks once you assign it. This change takes effect immediately.',
        action: 'Allow tasks',
        destructive: false,
        onConfirm: () => {
          if (!unchanged(model, findModel(snapshot.config, model.id))) return;
          save([{ op: 'edit_model', model: model.id, use: 'tasks' }], {
            focus: 'on-request', errorKey: 'on-request', done: () => { draft.useChanged = false; },
          });
        },
      });
    }
    draft.use = limited ? 'tasks' : 'on_request';
    draft.useChanged = true;
    clearIssue('save-model');
    render('on-request');
    content.querySelector('.use-impact')?.scrollIntoView({ block: 'nearest' });
  });
  const row = modelSetting(title, control, 'Exclude from automatic task assignments');
  row.classList.add('model-use');
  row.querySelector('.model-detail').id = 'model-use-info';
  control.setAttribute('aria-describedby', 'model-use-info');
  content.append(row);
  if (!model && !limited) {
    const menu = select('level', 'Add to level', [['', 'None'], ...tiers.map(t => [t, label(t)])],
      draft.tier, value => {
        draft.tier = value;
        clearIssue('save-model');
        render('level');
      });
    const level = modelSetting('Add to level', modelMenu(menu),
      draft.tier ? 'Use Auto effort for this level' : 'No automatic tasks until assigned');
    level.querySelector('.model-detail').id = 'level-impact';
    menu.setAttribute('aria-describedby', 'level-impact');
    content.append(level);
  }
}

function renderAssigned(config) {
  const model = findModel(config, at.model);
  if (!model) return content.append(hint('This model has been removed.'));
  content.append(group('model-setting model-current', modelIdentity(model)));
  const refs = model.used_by;
  const targets = [];
  if (model.use !== 'on_request') {
    for (const tier of tiers) {
      if (isLocal(model.provider) && tier !== 'light') continue;
      const entries = levelEntries(config, tier).filter(e => e.model === model.id);
      const value = entries.length ? entries.map(e => effortName(e.effort)).join(', ') : 'Not assigned';
      targets.push(modelAction('level-' + tier, label(tier), () => openPage({ page: 'level', tier }), value));
    }
  }
  for (const ref of refs) {
    if (ref.startsWith('level:')) continue;
    const [name] = usageNames([ref]);
    if (ref.startsWith('task:')) targets.push(modelAction(ref, name, () => openTask(ref.slice(5)), 'Custom list'));
    else if (ref === 'advisor' || ref === 'chooser') targets.push(modelAction(ref, name, () => openPage({ page: ref })));
    else targets.push(el('p', '', name));
  }
  if (!refs.length) content.append(hint(model.use === 'on_request'
    ? 'Available by request only.' : 'No automatic tasks until assigned.'));
  content.append(...targets);
}

function renderLocalModel(config, model) {
  const provider = model.provider;
  const tool = snapshot.tools?.find(t => t.name === provider);
  const saved = config.providers.find(p => p.name === provider);
  const current = { server: saved.server, model: model.cli_model_id };
  const several = config.models.filter(m => m.provider === provider).length > 1;
  content.append(group('model-setting model-current', modelIdentity(model)), hint(localUse));
  if (tool?.note || (tool && tool.state !== 'ready')) content.append(hint(toolState(tool)));
  const actions = group('row model-actions');
  if (!several && tool?.local_models?.length) {
    const models = tool.local_models;
    const selected = localSelection(tool, at.selected === undefined ? current : at.selected);
    const menu = localModelMenu(provider, models, selected, choice => {
      at.selected = choice || null;
      clearIssue('save-model');
      render('local-model');
    });
    const commit = button('save-model', 'primary model-wide', saved.enabled ? 'Save' : 'Save and turn on', () => {
      if (!selected || !unchanged(model, findModel(snapshot.config, model.id))) return;
      save([{ op: 'add_provider', provider, ...selected }], { done: leave, text: 'Local model saved' });
    });
    commit.disabled = !selected || (saved.enabled && selected.model === current.model && selected.server === current.server);
    content.append(menu);
    actions.append(commit);
  }
  content.append(modelAction('assigned', 'Assigned to', () => openPage({ page: 'assigned', model: model.id }),
    assignmentSummary(config, model)));
  const action = several ? 'Remove model' : 'Remove ' + label(provider);
  renderRemoval('remove-model', action, action + '?', 'This removes the model from its assignments. You can undo this change.', () => {
    if (!unchanged(model, findModel(snapshot.config, model.id))) return;
    const edit = several ? { op: 'remove_model', model: model.id } : { op: 'remove_provider', provider };
    save([edit], { done: leave, text: several ? 'Model removed' : label(provider) + ' removed' });
  });
  actions.prepend(content.querySelector('.removal'));
  content.append(actions);
}

function renderModel(config) {
  const { original, draft } = at;
  const model = original && findModel(config, original.id);
  if (original && !model) return content.append(hint('This model has been removed.'));
  if (model && isLocal(model.provider)) return renderLocalModel(config, model);
  const saveButton = button('save-model', 'primary model-wide', model ? 'Save' : 'Add model', saveModel);
  const options = providerOptions(config);
  if (!draft.provider) draft.provider = options[0] || '';
  if (!model && !options.length) return content.append(hint('Install a provider before adding a model.'));
  const provider = model ? el('span', 'model-value', label(model.provider))
    : modelMenu(select('provider', 'Provider', options.map(p => [p, label(p)]), draft.provider, value => {
      draft.provider = value;
      draft.quotas = null;
      clearIssue('save-model');
      render('provider');
    }));
  const providerRow = modelSetting('Provider', provider);
  if (providers.includes(draft.provider)) providerRow.prepend(providerLogo(draft.provider));
  providerRow.classList.add('model-provider-row');
  const fields = group('model-fields', modelField('name', 'Display name'), modelField('cli_model_id', 'Model ID'),
    modelField('efforts', 'Effort options', 'Separate options with commas. Leave blank for models without effort settings.'));
  const validate = () => { saveButton.disabled = !model && (!draft.name.trim() || !draft.cli_model_id.trim()); };
  fields.addEventListener('input', validate);
  validate();
  content.append(providerRow, fields);
  renderQuotas(config, model, providerRow);
  renderModelUse(model);
  const actions = group('row model-actions');
  if (model) {
    const refs = model.used_by;
    const uses = usageNames(refs);
    if (draft.use === 'on_request' && model.use !== 'on_request') {
      const affected = usageNames(refs.filter(ref => ref.startsWith('level:') || ref.startsWith('task:')));
      const changes = [];
      if (affected.length) changes.push('removes it from ' + list(affected));
      if (refs.includes('chooser')) changes.push('turns off Pacer AI');
      if (changes.length) {
        const impact = hint('Saving ' + list(changes) + '.');
        impact.classList.add('use-impact');
        impact.setAttribute('role', 'status');
        content.append(impact);
      }
    } else {
      const assigned = modelAction('assigned', 'Assigned to', () => openPage({ page: 'assigned', model: model.id }),
        assignmentSummary(config, model));
      if (!refs.some(ref => ref.startsWith('level:') || ref.startsWith('task:')) && draft.use === 'tasks') {
        assigned.firstChild.append(el('span', 'model-detail', 'No automatic tasks until assigned'));
      }
      content.append(assigned);
    }
    const impact = uses.length ? 'Also removes it from ' + list(uses) + '. ' : '';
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
    actions.append(content.querySelector('.removal'));
  }
  actions.append(saveButton);
  content.append(actions);
}

function parseEfforts(text) {
  return [...new Set(text.split(',').map(s => s.trim()).filter(Boolean))];
}

function saveModel() {
  if (saving) return;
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
      errorKey: 'save-model', text: name + ' added',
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
  const settings = group('model-advisor', switchRow('enable-advisor', 'Allow second opinions', !!enabled,
    { op: 'set_advisor_enabled', enabled: !enabled }));
  content.append(settings);
  if (!enabled) return;
  const models = catalog(config, true).filter(m => !isOff(config, m.provider));
  const companies = new Set(models.map(m => m.provider));
  const policy = select('advisor-who', 'Who can advise?', [
    ['other_company', 'Another provider'], ['any_other_model', 'Any other model'],
  ], who || 'other_company', value => save([{ op: 'set_advisor_who', who: value }]));
  settings.append(modelSetting('Advisor', modelMenu(policy)));
  const lists = advisorLists(config);
  // A custom list is never left, so it has to name a model that is on.
  const listed = automatic || [...lists.normal, ...lists.last_resort].some(p => models.some(m => m.id === p.model));
  if (!companies.size) settings.append(hint('No model is available to advise.'));
  else if (models.length === 1) settings.append(hint('A model can’t advise itself. Add another model for a second opinion.'));
  else if (who !== 'any_other_model' && companies.size === 1) {
    settings.append(hint(advisor.who_explicit ? 'With one provider, nobody can advise unless you choose “Any other model”.'
      : listed ? 'With one provider, another model on your plan advises, and the answer is labelled as from the same company.'
      : 'With one provider, nobody can advise until a list has one of its models.'));
  }
  choices('Model selection',
    choice('automatic', null, 'Follow Frontier', '', !!automatic, () => save([{ op: 'set_advisors_automatic' }])),
    choice('custom', null, 'Custom list', '', !automatic, () => {
      if (unchanged(lists, advisorLists(snapshot.config))) save([{ op: 'set_advisors', ...lists }]);
    }));
  if (automatic) content.append(hint('Editing either list switches to a custom selection.'));
  listEditor(config, 'normal', 'Ask first');
  if (!lists.normal.length) content.append(hint(lists.last_resort.length ? 'Only the hardest questions can get a second opinion.' : 'No advisors yet.'));
  listEditor(config, 'last_resort', 'Last resort');
  content.append(hint('Used for ultrahard questions only when first choices are unavailable or over pace.'));
}
