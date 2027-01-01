'use strict';

const $ = selector => document.querySelector(selector);
const bridge = window.__TAURI__;
function applyTheme(theme) {
  document.documentElement.dataset.theme = theme === 'blue' ? 'blue' : 'plum';
}

const content = $('#content');
const providerCatalog = window.__SWARMYARD_PROVIDERS__;
const providerFact = name => providerCatalog.find(p => p.name === name);
const providers = providerCatalog.filter(p => p.supported).map(p => p.name);
const hosts = Object.fromEntries(providerCatalog.filter(p => p.host)
  .map(p => [p.program, { name: p.host, provider: p.name }]));
// The levels of models, weakest first, and what the app calls them.
const tiers = ['light', 'standard', 'frontier'];
const roles = { light: 'Worker', standard: 'Mid', frontier: 'Frontier' };
const finite = Number.isFinite;
let now;

const reduce = matchMedia('(prefers-reduced-motion: reduce)');

function motion(node, from, to, duration, delay = 0) {
  if (reduce.matches) return;
  const animation = node.animate([from, to], {
    duration, delay, easing: 'cubic-bezier(.2,.7,.25,1)', fill: to.opacity === 0 ? 'forwards' : 'backwards',
  });
  return animation.finished.catch(() => {});
}

function el(tag, classes, text) {
  const node = document.createElement(tag);
  if (classes) node.className = classes;
  if (text != null) node.textContent = text;
  return node;
}

function group(classes, ...children) {
  const node = el('div', classes);
  node.append(...children);
  return node;
}

// Setup, Connected apps and the live card show the same text and send only
// the decision back. The file contents never go through the Markdown renderer.
function instructionReader(picker) {
  if (!picker) return 'No model is free. Updates that need a check will wait until you run sync again.';
  const { provider, cli_model_id, label: model } = picker;
  const company = providerFact(provider)?.company;
  const via = toolName(provider) + (company ? ' (' + company + ')' : '');
  return (model || cli_model_id) + ' via ' + via + ' will read your global instructions if a check is needed.';
}

function instructionChange({ file, before, after, reasons }, heading) {
  const title = heading || el('strong', 'path', file);
  const texts = el('dl');
  texts.append(el('dt', '', 'Before'), el('dd', '', before || 'No Swarmyard section yet.'),
    el('dt', '', 'After'), el('dd', '', after?.trim() ? after : 'Remove this rule. Other instructions stay unchanged.'));
  return group('change', title, ...reasons.map(reason => el('p', 'hint said', reason)), texts);
}

function reviewLead(review) {
  const target = hosts[review.cli]?.name || 'your apps';
  return 'Your instructions haven’t changed. Choose how to finish updating ' + target + '.';
}

function instructionReview(review) {
  const changes = group('instruction-review', ...review.proposals.map(item => instructionChange(item)));
  changes.dataset.review = review.id;
  changes.setAttribute('role', 'region');
  changes.setAttribute('aria-label', 'Proposed changes');
  changes.dataset.key = 'instructions';
  changes.tabIndex = 0;
  if (review.plain?.length) changes.append(el('p', 'hint',
    'Either choice also updates the standard section in ' + review.plain.join(', ') + '.'));
  return changes;
}

function updateAction(source, choice) {
  return choice ? { kind: choice, id: source.review.id } : { kind: 'prepare', picker: source.picker || null };
}

function updateNotes(notes) {
  return (notes || []).map(text => el('p', 'hint said', text));
}

function svg(tag, attributes) {
  const node = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, value);
  return node;
}

const paths = {
  search: 'M11.5 6.7a4.8 4.8 0 1 1-9.6 0 4.8 4.8 0 0 1 9.6 0m-1.3 3.4 4 4',
  under: 'M4 4l8 8m-7 0h7V5',
  ahead: 'M4 12l8-8M5 4h7v7',
  even: 'M2 8h12m-5-5 5 5-5 5',
  pause: 'M6 5.5v5M10 5.5v5M1.5 8a6.5 6.5 0 1 0 13 0 6.5 6.5 0 1 0-13 0',
  reset: 'M2 6a6.2 6.2 0 1 1 .6 5M2 2.5V6h3.5M8 4.7V8l2.4 1.4',
  credit: 'M2 6a6.2 6.2 0 1 1 .6 5M2 2.5V6h3.5M8 5.5v5M5.5 8h5',
  edit: 'M3 13 13 3M5 3h8v8',
  next: 'M6 3l5 5-5 5',
  pulse: 'M1.5 8h3l2-5 3 10 2-5h3',
  back: 'M10 3 5 8l5 5',
  up: 'M3 10l5-5 5 5',
  down: 'M3 6l5 5 5-5',
  choose: 'M5 6l3-3 3 3M5 10l3 3 3-3',
  add: 'M3 8h10M8 3v10',
  star: 'M8 2l1.8 3.8 4.2.6-3 2.9.7 4.2L8 11.5l-3.7 2 .7-4.2-3-2.9 4.2-.6z',
  remove: 'M3 8h10',
  list: 'M2 3.5h.01M6 3.5h8M2 8h.01M6 8h8M2 12.5h.01M6 12.5h8',
  trash: 'M2 4h12M6 4V2h4v2M4 4l.7 10h6.6L12 4M7 7v4M9 7v4',
  check: 'M3 8.5 6.5 12 13 4.5',
  cross: 'M4 4l8 8M12 4l-8 8',
  run: 'M6.5 5.2v5.6L11 8zM1.5 8a6.5 6.5 0 1 0 13 0 6.5 6.5 0 1 0-13 0',
  stop: 'M6 6h4v4H6zM1.5 8a6.5 6.5 0 1 0 13 0 6.5 6.5 0 1 0-13 0',
  wait: 'M8 4.5V8l2.5 1.5M1.5 8a6.5 6.5 0 1 0 13 0 6.5 6.5 0 1 0-13 0',
  update: 'M8 11V5M5.5 7.5 8 5l2.5 2.5M1.5 8a6.5 6.5 0 1 0 13 0 6.5 6.5 0 1 0-13 0',
  home: 'M1.7 7.4l5.5-5a1.2 1.2 0 0 1 1.6 0l5.5 5M3.3 6.1v6.3c0 .8.4 1.2 1.2 1.2h2V9.7h3v3.9h2c.8 0 1.2-.4 1.2-1.2V6.1',
  swap: 'M2 5h11.5m-3-3 3 3-3 3M14 11H2.5m3-3-3 3 3 3',
  undo: 'M6 3 2.3 6.7 6 10.4M2.5 6.7h6.7c3 0 4.5 1.7 4.5 4.5v1.3',
  you: 'M8 4.5V9M8 11.4v.1M1.5 8a6.5 6.5 0 1 0 13 0 6.5 6.5 0 1 0-13 0',
  share: 'M8 10V2M5 5l3-3 3 3M3 8v5.5h10V8',
};

function icon(name) {
  const node = svg('svg', { class: 'glyph', viewBox: '0 0 16 16', 'aria-hidden': true });
  node.append(svg('path', { d: paths[name] }));
  return node;
}

function flame() {
  const node = svg('svg', { class: 'flame', viewBox: '0 0 18 22', 'aria-hidden': true });
  node.append(svg('path', { 'fill-rule': 'evenodd', d: 'M8.2.8c.2-.4.6-.4.9-.2 3.2 2.3 5 5.1 4.8 8 .8-.4 1.4-1.1 1.9-2 .2-.4.7-.4.9 0 .8 1.9 1.1 3.7 1 5.5C17.5 17 14 21 9 21 4.2 21 .6 17.5.5 12.9.4 10.2 1.8 7.8 4.3 5.2c.3-.3.7-.2.8.2.2 1.1.6 2 1.3 2.7C8.1 6.3 8.8 3.8 8.2.8ZM9 19.6c2.1 0 3.8-1.5 3.8-3.7 0-1.4-.7-2.7-1.8-4-.2 1.2-.9 2-1.5 2.4.2-1.9-.5-3.4-1.7-4.4.1 2.5-2.7 3.5-2.7 6.1 0 2 1.7 3.6 3.9 3.6Z' }));
  return node;
}

const burnText = 'Stronger models, bigger swarms. Uses limits faster.';

// The milliseconds Burn still has, or 0.
function burnLeft(modes) {
  const on = modes?.active;
  return on?.mode === 'burn' ? Math.max(0, Date.parse(on.until) - now) : 0;
}

function label(value) {
  if (!value) return '';
  if (roles[value]) return roles[value];
  const provider = providerFact(value);
  if (provider) return provider.product;
  if (value === 'ui') return 'UI';
  if (value === 'xhigh') return 'X-high';
  if (value === 'five_hour') return '5-hour';
  return value.charAt(0).toUpperCase() + value.slice(1).replaceAll('_', ' ');
}

const taskNames = {
  mechanical: ['Mechanical edits', 'Renames, formatting'],
  triage: ['Triage', 'Summaries, sorting logs'],
  exploration: ['Exploration', 'Code search, test runs'],
  research: ['Research', 'Find and compare sources'],
  browser: ['Browser', 'Interact with websites'],
  implementation: ['Implementation', 'Features, fixes, tests'],
  docs: ['Documentation', 'Guides, articles, translations'],
  data: ['Data', 'Queries, spreadsheets, charts'],
  ui: ['Interface design', 'Layout and visual polish'],
  review: ['Code review', 'Find defects in changes'],
  architecture: ['Architecture', 'System design, refactoring'],
  scientific: ['Scientific work', 'Calculations, statistics'],
  verification: ['Verification', 'Fact checks'],
  animation: ['Animation', 'Motion and transitions'],
  critique: ['Visual review', 'Critique a design'],
  image: ['Images', 'Make or edit pictures'],
};

function words(key) {
  const text = (key || '').replaceAll('-', ' ').replace(/\bxhigh$/, 'x-high');
  return text.charAt(0).toUpperCase() + text.slice(1);
}

function taskName(key) {
  return Object.hasOwn(taskNames, key) ? taskNames[key][0] : words(key);
}

function toolName(name) {
  return providerFact(name)?.host || label(name);
}

const isLocal = name => providerFact(name)?.rank === 'local';
const localUse = 'Runs on this computer for small, read-only jobs. Swarmyard tries other providers first.';

function localModelName(provider, choice) {
  if (!choice.server) return choice.model;
  const app = providerFact(provider)?.servers?.[choice.server] || choice.server;
  return app + ' · ' + choice.model;
}

// Keep choices by server and ID. A new scan may reorder the list.
function localSelection(tool, picked) {
  const models = tool?.local_models || [];
  if (picked === undefined && models.length === 1) return models[0];
  return models.find(m => m.server === picked?.server && m.model === picked?.model);
}

function localModelMenu(provider, models, selected, change) {
  const menu = el('select', 'local-model');
  menu.dataset.key = 'local-model';
  menu.setAttribute('aria-label', 'Local model');
  menu.append(new Option('Choose a model', ''));
  for (const [i, choice] of models.entries()) {
    menu.append(new Option(localModelName(provider, choice), String(i), false, choice === selected));
  }
  menu.addEventListener('change', () => change(models[menu.value]));
  return menu;
}

function toolState(tool) {
  if (tool.note) return tool.note;
  const title = words(tool.label);
  if (tool.state === 'not_signed_in') return title + '. Sign in to ' + toolName(tool.name) + '.';
  if (tool.state === 'update_needed' && tool.min_version) {
    const limit = providerFact(tool.name)?.unsupported_from;
    return title + '. Install ' + tool.min_version + (limit ? ' or later, below ' + limit + '.' : ' or later.');
  }
  if (tool.state === 'name_only') {
    return 'Swarmyard can’t read the quota. Works by name, or when no main provider is in use.';
  }
  if (tool.state === 'ready' && tool.checked == null) return title + ', missing from your settings';
  return title;
}

function providerLogo(name, tinted = false) {
  if (!providers.includes(name) || isLocal(name)) {
    const letter = el('span', 'logo initial', label(name).slice(0, 1));
    letter.setAttribute('aria-hidden', 'true');
    return letter;
  }
  if (tinted) {
    const logo = el('span', 'logo tinted');
    logo.setAttribute('aria-hidden', 'true');
    logo.style.mask = 'url(' + name + '.svg) center / contain no-repeat';
    return logo;
  }
  const logo = el('img', 'logo');
  logo.alt = '';
  logo.src = name + '.svg';
  return logo;
}

// A level of models: the filled bars show its strength.
function strength(tier) {
  const node = svg('svg', { class: 'strength', viewBox: '0 0 16 16', 'aria-hidden': true });
  tiers.forEach((each, i) => node.append(svg('rect', { x: 1 + i * 5, y: 10 - i * 4, width: 4,
    height: 5 + i * 4, rx: 1, class: i <= tiers.indexOf(tier) ? 'on' : 'off' })));
  return node;
}

const swarmStates = {
  running: ['run', 'good', 'Running'],
  paused: ['pause', 'attention', 'Paused'],
  done: ['check', 'good', 'Done'],
  failed: ['cross', 'bad', 'Failed'],
  stopped: ['stop', 'quiet', 'Stopped'],
};
const stepStates = {
  waiting: ['wait', 'quiet', 'Waiting'],
  running: ['run', 'good', 'Working'],
  done: ['check', 'good', 'Done'],
  failed: ['cross', 'bad', 'Failed'],
  skipped: ['remove', 'quiet', 'Skipped'],
  conflict: ['you', 'attention', 'Not merged'],
};

// The same diagonal dot wave as the Orca panel. Working is indeterminate.
function stepMark(state, symbol) {
  const mark = el('span', 'step-mark ' + state);
  if (state !== 'running') {
    mark.append(icon(symbol));
    return mark;
  }
  const dots = svg('svg', { viewBox: '0 0 24 24', 'aria-hidden': true });
  for (let i = 0; i < 9; i++) {
    dots.append(svg('circle', { cx: 5 + i % 3 * 7, cy: 5 + Math.floor(i / 3) * 7, r: 2.6 }));
  }
  mark.append(dots);
  return mark;
}

// Only running swarms consume shared slots. Waiting on a dependency
// does not put a step in the scheduler's ready queue.
function swarmLoad(swarms) {
  let working = 0;
  let queued = 0;
  for (const swarm of swarms || []) {
    if (swarm.state !== 'running' || swarm.kind === 'run') continue;
    working += (swarm.tasks || swarm.agents || []).filter(t => t.state === 'running').length;
    queued += swarm.queued || 0;
  }
  return { working, queued };
}

function slotSummary(working, limit) {
  return working > limit ? working + ' working, limit ' + limit : working + ' of ' + limit + ' working';
}

function queueNote(working, limit) {
  if (!limit) return 'Waiting for an agent.';
  if (working >= limit) return 'All slots are busy. Steps start as slots free up.';
  const free = limit - working;
  return free + (free === 1 ? ' slot open.' : ' slots open.') + ' Older runs may use a lower limit.';
}

function isOpen(swarm) {
  return swarm.state === 'running' || swarm.state === 'paused';
}

function status([symbol, tone, text], live) {
  return group('status ' + tone, icon(symbol), live || el('span', '', text));
}

// Keep ticking from the host's reading between snapshots.
let offset = 0;
function syncClock(timestamp) {
  const local = Date.now();
  offset = (Date.parse(timestamp) || local) - local;
  tick();
}

function tick() {
  now = Date.now() + offset;
}

const clock = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit' });
const weekday = new Intl.DateTimeFormat('en', { weekday: 'short' });
const date = new Intl.DateTimeFormat('en-GB', { day: 'numeric', month: 'short' });

function when(time) {
  const day = new Date(time).toDateString() === new Date(now).toDateString() ? 'today'
    : time - now < 6 * 86400000 ? weekday.format(time) : date.format(time);
  return day + ' at ' + clock.format(time);
}

// Three digits tell enough about a number of tokens.
function shortCount(value) {
  return value.toLocaleString('en', { notation: 'compact', maximumSignificantDigits: 3 });
}

const tokenCount = (tokens, whole) => (whole ? '' : 'At least ') + shortCount(tokens);

// Hours, never days, so that the limit and the reset can be compared at a glance.
function inHours(ms) {
  const minutes = Math.max(1, Math.round(ms / 60000));
  if (minutes < 120) return minutes + ' min';
  return Math.round(minutes / 60) + ' h';
}

function calendarDay(time) {
  return weekday.format(time) + ' ' + date.format(time);
}

function calendarTime(time) {
  return calendarDay(time) + ' ' + clock.format(time);
}

// A weekday alone can mean today or next week, and monthly limits can be farther out.
function usageTime(time) {
  const local = new Date(time);
  const today = new Date(now);
  if (local.toDateString() !== today.toDateString()
    && (local.getDay() === today.getDay() || Math.abs(time - now) >= 7 * 86400000)) return calendarTime(time);
  return weekday.format(time) + ' ' + clock.format(time);
}

// The duration is always measured from now, never from a predicted limit.
function resetLabel(time) {
  return time > now ? 'in ' + inHours(time - now).replace(' h', 'h') : 'due';
}

function resetDescription(time) {
  return (time > now ? 'Resets ' : 'Reset due ') + calendarTime(time)
    + (time > now ? ' (' + resetLabel(time) + ')' : '');
}

function span(ms) {
  const minutes = Math.floor(ms / 60000);
  const hours = Math.floor(minutes / 60);
  const days = Math.floor(hours / 24);
  if (days) return days + 'd' + (hours % 24 ? ' ' + hours % 24 + 'h' : '');
  if (hours) return hours + 'h' + (minutes % 60 ? ' ' + minutes % 60 + 'm' : '');
  return minutes > 0 ? minutes + 'm' : '<1m';
}

// Text that changes as time goes by, updated in place.
function timed(text) {
  const node = el('span', 'timed', text());
  node.text = text;
  return node;
}

function updateTimes() {
  for (const node of content.querySelectorAll('.timed')) {
    const text = node.text();
    if (node.textContent !== text) node.textContent = text;
  }
}

function dismissOnBackdrop(dialog) {
  dialog.addEventListener('click', event => {
    if (event.target !== dialog) return;
    const rect = dialog.getBoundingClientRect();
    if (event.clientX < rect.left || event.clientX > rect.right ||
        event.clientY < rect.top || event.clientY > rect.bottom) dialog.close();
  });
}

// Keep the caller mounted while the user decides. Text comes from the current
// task or model and can contain user input.
const confirmation = el('dialog');
confirmation.id = 'confirmation';
confirmation.setAttribute('aria-labelledby', 'question');
confirmation.setAttribute('aria-describedby', 'impact');
dismissOnBackdrop(confirmation);

function confirmChange({ title, description, action, onConfirm, onCancel, destructive = true }) {
  if (confirmation.open) return;
  const question = el('h2', '', title);
  question.id = 'question';
  const impact = el('p', '', description);
  impact.id = 'impact';
  const cancel = el('button', '', 'Cancel');
  cancel.autofocus = true;
  cancel.addEventListener('click', () => confirmation.close());
  const confirm = el('button', destructive ? '' : 'primary', action);
  confirm.id = 'confirm';
  confirm.addEventListener('click', () => confirmation.close('accept'));
  confirmation.replaceChildren(question, impact, group('', cancel, confirm));
  if (!confirmation.isConnected) document.body.append(confirmation);
  confirmation.returnValue = '';
  confirmation.addEventListener('close', () => {
    if (confirmation.returnValue === 'accept') onConfirm();
    else onCancel?.();
  }, { once: true });
  confirmation.showModal();
}

function button(key, classes, text, click) {
  const b = el('button', classes, text);
  b.dataset.key = key;
  b.addEventListener('click', () => {
    b.focus({ preventScroll: true }); // WebKit doesn't focus a clicked button.
    click();
  });
  return b;
}

function toggle(key, name, checked, click) {
  const b = button(key, 'toggle', '', click);
  b.setAttribute('role', 'switch');
  b.setAttribute('aria-label', name);
  b.setAttribute('aria-checked', String(checked));
  b.append(el('span', 'switch'));
  return b;
}

function segmentedControl(label, choices, selected, change) {
  const box = group('segmented');
  box.setAttribute('role', 'group');
  box.setAttribute('aria-label', label);
  for (const [id, text, key] of choices) {
    const item = button(key, '', text, () => { if (id !== selected) change(id); });
    item.setAttribute('aria-pressed', String(id === selected));
    box.append(item);
  }
  return box;
}

// Setup holds this draft until Finish. App settings save it as one undoable edit.
function cardPicker({ live_card = true, card_style = 'bubble', dock_hover = false }, change) {
  const update = patch => change({ live_card, card_style, dock_hover, ...patch });
  const box = el('section', 'card-picker');
  const name = 'Show agent activity';
  box.append(group('card-line', el('strong', '', name), toggle('live-card', name, live_card,
    () => update({ live_card: !live_card }))));
  if (!live_card) {
    box.append(el('p', '', 'Runs are still available in Swarm. Burn and setup notices still appear.'));
    return box;
  }
  const docked = card_style !== 'bubble';
  const option = (key, text, selected, patch) => {
    const item = button('card-' + key, '', text, () => { if (!selected) update(patch); });
    item.setAttribute('aria-pressed', String(selected));
    return item;
  };
  const styles = group('card-styles');
  styles.setAttribute('role', 'group');
  styles.setAttribute('aria-label', 'Activity style');
  for (const [id, label, active] of [['bubble', 'Floating bubble', !docked], ['dock', 'Swarm Dock', docked]]) {
    const style = option(id, label, active, { card_style: id === 'bubble' ? 'bubble' : 'dock_right' });
    const mini = group('card-mini ' + id, group('card-shape', el('span', 'mark'), el('span', 'card-dot')));
    mini.setAttribute('aria-hidden', 'true');
    if (id === 'dock' && card_style === 'dock_left') mini.classList.add('left');
    style.prepend(mini);
    styles.append(style);
  }
  box.append(styles);
  if (!docked) {
    box.append(el('p', '', 'Opens as agents join. Drag the bubble anywhere and hover to see details.'));
    return box;
  }
  const edge = segmentedControl('Screen edge', [['dock_left', 'Left', 'card-left'], ['dock_right', 'Right', 'card-right']],
    card_style, side => update({ card_style: side }));
  box.append(group('card-line', 'Screen edge', edge),
    group('card-line', 'Open on hover', toggle('dock-hover', 'Open on hover', dock_hover,
      () => update({ dock_hover: !dock_hover }))),
    el('p', '', dock_hover ? 'Hover or click to open. Choose Pin open to keep it visible.'
      : 'Click to open. Drag up or down to move.'));
  return box;
}

// Both surfaces count open runs, even when several share a project. A snapshot
// must not reset a user's disclosure choices unless the density changes.
function runDisclosures() {
  let compact = false;
  const overrides = new Map();
  const completed = new Set();
  function set(key, open) {
    if (compact && open) overrides.clear();
    overrides.set(key, open);
  }
  return {
    sync(keys, visibleKeys = keys) {
      const current = new Set(visibleKeys);
      const next = new Set(keys).size > 3;
      if (next !== compact) overrides.clear();
      compact = next;
      for (const key of overrides.keys()) if (!current.has(key)) overrides.delete(key);
      for (const key of completed) if (!current.has(key)) completed.delete(key);
    },
    get compact() { return compact; },
    open: (key, active = true) => overrides.get(key) ?? (active && !compact),
    set,
    toggle(key) { set(key, !this.open(key)); },
    doneOpen: key => completed.has(key),
    showDone(key, show) { if (show) completed.add(key); else completed.delete(key); },
    reset() { compact = false; overrides.clear(); completed.clear(); },
  };
}

function agentPile(agents) {
  const pile = el('span', 'agent-pile');
  pile.setAttribute('aria-hidden', 'true');
  for (const { provider } of agents.slice(0, 4)) {
    const face = el('span', 'agent-face');
    face.append(providerLogo(provider || '', true));
    pile.append(face);
  }
  return pile;
}

const limitRows = [
  { key: 'at_once', name: 'Agents at once', numeric: true, min: 1, text: String },
  { key: 'agents', name: 'Agents per swarm', numeric: true, min: 1, max: 40, text: String },
  { key: 'hours', name: 'Time limit', min: 0.5, max: 6, step: 0.5, text: hoursText },
  { key: 'weekly_share', name: 'Weekly share per provider', min: 1, max: 100, step: 5, text: n => n + '%' },
];

function hoursText(hours) {
  if (hours < 1) return Math.round(hours * 60) + ' minutes';
  return hours === 1 ? '1 hour' : hours + ' hours';
}

function limitChoices(row, value) {
  const choices = new Set([value, row.min]);
  for (let i = row.step; i <= row.max; i += row.step) choices.add(i);
  return [...choices].sort((a, b) => a - b).map(n => [n, row.text(n)]);
}

function agentNumber(row, current, save, reject) {
  const field = el('input', 'agent-number');
  field.type = 'number';
  field.inputMode = 'numeric';
  field.required = true;
  field.min = row.min;
  field.step = '1';
  if (row.max) field.max = row.max;
  field.value = current;
  field.dataset.key = 'limit-' + row.key;
  field.setAttribute('aria-label', row.name);
  field.addEventListener('keydown', event => {
    if (event.isComposing || !['Escape', 'Enter'].includes(event.key)) return;
    event.preventDefault();
    event.stopPropagation();
    if (event.key === 'Escape') field.value = current;
    field.blur();
  });
  field.addEventListener('change', () => {
    const value = field.valueAsNumber;
    if (!field.validity.valid || !Number.isSafeInteger(value)) {
      field.value = current;
      reject(row.max ? 'Enter a whole number from 1 to ' + row.max + '.' : 'Enter a positive whole number.');
    } else if (value !== current) save(value);
  });
  return field;
}

function slotMeter(working, limit) {
  const bar = group('agent-slots');
  bar.setAttribute('aria-hidden', 'true');
  if (limit > 20) {
    const fill = el('i', 'taken');
    fill.style.width = Math.min(100, 100 * working / limit) + '%';
    bar.classList.add('continuous');
    bar.append(fill);
  } else {
    for (let i = 0; i < limit; i++) bar.append(el('i', i < working ? 'taken' : ''));
  }
  return bar;
}
