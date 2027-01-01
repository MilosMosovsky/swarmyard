'use strict';

// The onboarding window: three pages and an end. Everything the user chose is
// kept in the variables below, so a page can be drawn again at any time.

const taglines = {
  light: 'Cheap and fast',
  standard: 'Everyday work',
  frontier: 'The hardest jobs',
};
const planNames = { claude: 'Claude', codex: 'ChatGPT', antigravity: 'Gemini' };

const main = $('main');
const problemBox = $('#problem');
const backButton = $('#back');
const nextButton = $('#next');
const recheckButton = $('#recheck');
const laterButton = button('later', 'link', 'Set up later', close);
laterButton.id = 'later';
if (window.__TAURI_INTERNALS__ && navigator.platform.startsWith('Mac')) document.body.classList.add('overlay');

let snapshot = null;
let loads = 0; // only the last one asked for counts
let page = 0;
let shownPage = null;
let detail = '';
let returnScroll = 0;
let chosen = ''; // the profile
let chosenCard = null;
let picked = false; // the user chose it, so a new suggestion leaves it alone
let adjusted = {}; // profile -> what the user changed in it
let check = { status: 'waiting', edits: [] };
// The checker can reorder its results, or fail between two successful checks.
const accepted = new Set();
const providerChoices = new Map();
let pickedLocal;
const editKey = edit => JSON.stringify([edit.file, edit.old, edit.new]);
const selectedEdits = () => check.edits.flatMap((edit, i) => accepted.has(editKey(edit)) ? [i] : []);
const opened = new Set(); // the rows that are unfolded
let setupNotes = [];
let finishing = ''; // '', 'working', 'failed', 'done'
let problem = '';

// --- Words

function list(items, last = 'and') {
  if (items.length < 2) return items.join('');
  return items.slice(0, -1).join(', ') + ' ' + last + ' ' + items.at(-1);
}

function count(number, one, many) {
  return number + ' ' + (number === 1 ? one : many);
}

function agentName(cli) {
  return hosts[cli.cli]?.name || cli.cli;
}

function planOf(provider) {
  const name = planNames[provider.name] || label(provider.name);
  const plan = label(provider.plan);
  if (!plan) return name;
  return plan.toLowerCase().startsWith(name.toLowerCase()) ? plan : name + ' ' + plan;
}

// --- What was found and chosen

function setupModel(tool) {
  return localSelection(tool, pickedLocal === undefined ? tool.current : pickedLocal);
}

function choices() {
  const selected = {};
  for (const tool of snapshot?.tools || []) {
    if (tool.checked == null) continue;
    const on = providerChoices.get(tool.name) ?? tool.checked;
    if (on && isLocal(tool.name)) {
      const choice = setupModel(tool);
      if (choice) selected[tool.name] = choice;
    } else selected[tool.name] = on;
  }
  return selected;
}

function selectedPlans() {
  const on = choices();
  return snapshot.providers.filter(p => on[p.name] && !isLocal(p.name));
}

function agents() {
  return (snapshot?.clis || []).filter(c => c && c.state !== 'not_installed');
}

function profile() {
  return snapshot?.profiles.find(p => p.id === chosen);
}

function changesOf(part) {
  adjusted[chosen] ||= { limits: {}, kinds: {} };
  return adjusted[chosen][part];
}

function valueOf(part, key) {
  return changesOf(part)[key] ?? profile()[part][key];
}

// Keeps only what differs from the profile.
function setValue(part, key, value) {
  if (value === profile()[part][key]) delete changesOf(part)[key];
  else changesOf(part)[key] = value;
}

function differs(part, key) {
  return key in changesOf(part);
}

function anyDiffers() {
  return Object.keys(changesOf('limits')).length + Object.keys(changesOf('kinds')).length > 0;
}

// What the config says today, as far as this page can set it.
function currentValues() {
  const { limits, kinds } = snapshot.current || {};
  return [
    ...limitRows.filter(row => finite(limits?.[row.key])).map(row => ['limits', row.key, limits[row.key]]),
    ...Object.keys(profile().kinds).filter(kind => tiers.includes(kinds?.[kind]))
      .map(kind => ['kinds', kind, kinds[kind]]),
  ];
}

// --- Parts

function input(type, key, checked, change) {
  const node = el('input');
  node.type = type;
  node.checked = checked;
  node.dataset.key = key;
  node.addEventListener('change', () => {
    node.focus({ preventScroll: true });
    change(node.checked);
  });
  return node;
}

function heading(text) {
  const node = el('h1', '', text);
  node.tabIndex = -1; // a new page starts here, for the keyboard and for VoiceOver
  return node;
}

function section(title, ...children) {
  const node = el('section');
  node.append(el('h2', '', title), ...children);
  return node;
}

function atWork(text) {
  return group('status quiet', el('span', 'ring'), el('span', '', text));
}

// A row that unfolds what `inside` gives.
function unfolding(key, parts, inside) {
  const isOpen = opened.has(key);
  const head = button(key, 'row press', '', () => {
    if (!opened.delete(key)) opened.add(key);
    render();
  });
  head.setAttribute('aria-expanded', String(isOpen));
  head.append(...parts, icon(isOpen ? 'down' : 'next'));
  return isOpen ? group('', head, inside()) : head;
}

function hero(title, lead) {
  const banner = group('hero landscape moon', heading(title), el('p', 'lead', lead));
  banner.setAttribute('data-tauri-drag-region', '');
  if (finishing !== 'done' && finishing !== 'working') banner.append(laterButton);
  return banner;
}

function openDetail(view) {
  returnScroll = main.scrollTop;
  detail = view;
  render();
}

function backToPage() {
  const key = detail;
  detail = '';
  render(key);
  main.scrollTop = returnScroll;
}

function announce(text) {
  $('#announce').textContent = text;
}

// --- Page 1: welcome

function providerRow(tool) {
  const { name, checked } = tool;
  const fact = providerFact(name);
  const plan = snapshot.providers.find(p => p.name === name);
  const row = el(checked == null ? 'div' : 'label', 'row');
  const title = group('grow', el('strong', '', toolName(name)));
  const local = isLocal(name);
  const details = local ? [] : [fact.company];
  if (tool.local_models?.length > 1) details.push(count(tool.local_models.length, 'model', 'models') + ' available');
  if (plan?.plan) details.push(planOf(plan));
  if (details.length) title.append(el('span', 'small', details.join(', ')));
  row.append(providerLogo(name), title, el('span', 'value', toolState(tool)));
  if (checked != null) {
    const tick = input('checkbox', 'provider-' + name, providerChoices.get(name) ?? checked, on => {
      providerChoices.set(name, on);
      if (local) render();
    });
    tick.setAttribute('aria-label', 'Use ' + toolName(name));
    row.append(tick);
    if (local) {
      const box = group('', row, el('p', 'hint', localUse));
      const choice = setupModel(tool);
      if (tool.local_models.length === 1 && choice) {
        title.append(el('span', 'small', localModelName(name, choice)));
      } else {
        const menu = localModelMenu(name, tool.local_models, choice, model => {
          pickedLocal = model || null;
        });
        menu.disabled = !tick.checked;
        menu.options[0].text = 'Choose a model or skip for now';
        box.append(menu);
      }
      return box;
    }
  }
  return row;
}

function providerSections() {
  if (!snapshot) return [section('Main', problem ? el('p', 'hint', 'Could not read your plans.') : atWork('Looking for your plans…'))];
  const tools = snapshot.tools || [];
  const main = tools.filter(t => providerFact(t.name)?.rank === 'main');
  const others = tools.filter(t => providerFact(t.name)?.rank !== 'main');
  const sections = [section('Main', group('plans', ...main.map(providerRow)))];
  if (!main.length) {
    sections[0].append(el('p', 'hint', 'No main provider found. You can finish setup without one.'));
  }
  if (others.length) {
    const extra = section('Also found', group('plans', ...others.map(providerRow)));
    if (others.some(t => !isLocal(t.name) && t.checked != null && t.state === 'ready')) {
      extra.append(el('p', 'hint', 'Backups take work when no main provider at that level can stay on pace.'));
    }
    sections.push(extra);
  }
  if (tools.some(t => t.checked != null && !isLocal(t.name))) {
    const message = tools.some(t => isLocal(t.name) && t.checked != null)
      ? 'Only the checked cloud providers receive prompts and project files for their tasks.'
      : 'When you finish setup, the companies behind the checked providers will receive prompts and project files for their tasks.';
    sections.at(-1).append(el('p', 'hint', message));
  }
  sections.at(-1).append(button('look-again', 'link', 'Look again', load));
  return sections;
}

function changeItem(edit, index) {
  const tick = input('checkbox', 'edit-' + index, accepted.has(editKey(edit)), on => {
    if (on) accepted.add(editKey(edit));
    else accepted.delete(editKey(edit));
    render();
  });
  tick.setAttribute('role', 'switch');
  const label = el('label', 'row');
  label.append(el('strong', 'grow path', edit.file),
    el('span', 'value', tick.checked ? 'Selected' : 'Skipped'), tick);
  return instructionChange({ file: edit.file, before: edit.old, after: edit.new,
    reasons: edit.why && check.edits.length > 1 ? [edit.why] : [] }, label);
}

function reviewPage() {
  if (check.status === 'working') return [hero('Review your instructions', 'Checking for changes…')];
  const n = check.edits.length;
  const lead = n === 1 ? check.edits[0].why || 'One rule prevents Swarmyard from choosing a model.'
    : n + ' rules prevent Swarmyard from choosing a model.';
  return [
    hero('Review your instructions', lead),
    section(n === 1 ? 'Proposed change' : 'Proposed changes', ...check.edits.map(changeItem)),
    el('p', 'hint backup', 'Only changes you select apply when you finish. Swarmyard keeps a backup of each file.'),
    el('p', 'hint', instructionReader(snapshot.picker)),
  ];
}

function reviewButton() {
  const row = button('review', 'row press', '', () => openDetail('review'));
  row.append(el('strong', 'grow', 'Agent instructions'),
    el('span', 'value', selectedEdits().length + ' of ' + count(check.edits.length, 'change', 'changes') + ' selected'), icon('next'));
  return row;
}

function checkResult() {
  const { status: state, message, by } = check;
  const heading = el('h2', 'grow', 'Agent instructions');
  const said = text => el('p', 'hint said', text + (by ? ' Checked by ' + by + '.' : ''));
  if (state === 'waiting' && snapshot) {
    return group('check', group('row', heading), said(instructionReader(snapshot.picker)),
      button('check-instructions', 'link', 'Check instructions', runCheck));
  }
  if (state === 'conflicts') return group('check', reviewButton(), said('Review rules that prevent model selection.'));
  if (state === 'clean') {
    return group('check', group('row', heading, el('span', 'value', 'No changes'), icon('check')),
      said('Swarmyard checks for rules that would prevent model selection.'));
  }
  if (state === 'skipped' || state === 'failed') {
    const failed = state === 'failed';
    return group('check', group('row', heading, status(failed ? ['you', 'attention', 'Check failed'] : ['remove', 'quiet', 'Not checked'])),
      said([message, failed && 'You can continue without checking.'].filter(Boolean).join(' ')),
      said(instructionReader(snapshot.picker)), button('check-again', 'link', failed ? 'Try again' : 'Check again', runCheck));
  }
  return group('check', group('row', heading, atWork('Checking…')),
    said(snapshot ? instructionReader(snapshot.picker) : 'Looking for a model…'));
}

function welcomePage() {
  return [
    hero('Welcome to Swarmyard', 'Share work across your AI plans without juggling limits.'),
    ...providerSections(),
    checkResult(),
  ];
}

// --- Page 2: a profile

function suggestedReason() {
  const there = selectedPlans();
  const large = there.filter(p => p.size >= 2);
  const name = snapshot.profiles.find(p => p.id === snapshot.suggested)?.name;
  const unread = worksUnread() &&
    snapshot.tools.find(t => choices()[t.name] && t.state === 'name_only');
  if (unread) return 'Swarmyard can’t read ' + toolName(unread.name) + '’s quota, but still gives it work.';
  if (!name) return 'Choose how much of each plan a swarm can use.';
  if (large.length) return name + ' fits ' + list(large.map(planOf)) + '.';
  return name + (there.some(p => p.plan) ? ' fits your current plans.' : ' is the default when plan sizes are unknown.');
}

function profileCard(each) {
  const { at_once, agents: total, hours, weekly_share } = each.limits;
  const radio = input('radio', 'profile-' + each.id, each.id === chosen, () => {
    chosen = each.id;
    picked = true;
    render();
  });
  radio.name = 'profile';
  const card = el('label', 'row card');
  card.title = each.about;
  const facts = group('small facts', el('span', '', at_once + ' at once, ' + total + ' per swarm'),
    el('span', '', hoursText(hours) + ' · ' + weekly_share + '% weekly'));
  card.append(group('grow', el('strong', '', each.name), facts));
  if (each.id === snapshot.suggested) card.append(el('span', 'value', 'Default'));
  card.append(radio);
  return card;
}

// A backup whose quota cannot be read gets work on its own only while no main
// provider is on. A main provider without a checkbox stays as the settings have it.
function worksUnread() {
  const on = choices();
  return !snapshot.providers.some(p => providerFact(p.name)?.rank === 'main' && (on[p.name] ?? p.size > 0));
}

function automaticModels(models) {
  const on = choices();
  const unread = worksUnread();
  return models?.filter(model => on[model.provider] && snapshot.tools.some(t => t.name === model.provider &&
    (t.state === 'ready' || unread && t.state === 'name_only')));
}

// As the router does it: while no model of a job's own list is in use, its level
// decides, except for images.
function ownModels(kind) {
  const models = automaticModels(snapshot.own?.[kind]);
  return models?.length || kind === 'image' ? models : undefined;
}

function levelNames(tier) {
  const models = automaticModels(snapshot.levels?.[tier] || []);
  const names = models.filter(m => !isLocal(m.provider)).map(m => m.name);
  if (tier === 'light') {
    const selected = choices();
    for (const tool of snapshot.tools) {
      const choice = selected[tool.name];
      if (!isLocal(tool.name) || !choice) continue;
      if (!tool.current || models.some(m => m.provider === tool.name)) names.push(choice.model + ' (read-only)');
    }
  }
  return names;
}

function nextModels(models) {
  return models.length > 1 ? 'then ' + list(models.slice(1).map(m => m.name)) : '';
}

// The jobs with models of their own, those with the same ones in one row.
function jobsByModel() {
  const rows = new Map();
  for (const kind of Object.keys(profile().kinds)) {
    const models = ownModels(kind);
    if (!models) continue;
    const key = models.map(m => m.name).join();
    if (!rows.has(key)) rows.set(key, { models, jobs: [] });
    rows.get(key).jobs.push(taskName(kind));
  }
  return [...rows.values()].map(({ models, jobs }) => group('row tier',
    models.length ? providerLogo(models[0].provider) : icon('you'),
    group('grow', group('tier-name', el('strong', '', models[0]?.name || 'Not possible yet'),
      el('span', 'small', models.length ? nextModels(models) : 'No matching provider selected')),
    el('p', '', list(jobs.sort())))));
}

// Which jobs the chosen profile gives to each level, strongest first.
function jobsByLevel() {
  const { kinds } = profile();
  return [...tiers].reverse().map(tier => {
    const jobs = Object.keys(kinds).filter(kind => kinds[kind] === tier && !ownModels(kind)).map(taskName).sort();
    const models = levelNames(tier);
    return group('row tier', strength(tier), group('grow',
      group('tier-name', el('strong', '', roles[tier]), el('span', 'small', models.join(', ') || 'No models yet')),
      el('p', '', jobs.length ? list(jobs) : 'Nothing')));
  });
}

function profilePage() {
  const cards = group('cards', ...snapshot.profiles.map(profileCard));
  cards.setAttribute('role', 'radiogroup');
  cards.setAttribute('aria-label', 'Workload');
  const who = unfolding('assignments', [el('strong', 'grow', 'Who does what'),
    el('span', 'value', count(Object.keys(profile().kinds).length, 'assignment', 'assignments'))],
    () => group('breakdown', ...jobsByLevel(), ...jobsByModel()));
  return [
    hero('Choose a starting mode', suggestedReason()),
    section('Workload', cards),
    group('check', who, el('p', 'hint', Object.entries(choices()).some(([name, choice]) => isLocal(name) && choice)
      ? 'Weekly limits apply only to providers with a quota. You can adjust them on the next screen.'
      : 'The weekly limit applies to each provider for a single swarm. Adjust the limits on the next screen.')),
  ];
}

// --- Page 3: the setup

function fromProfile(text) {
  return el('span', 'differs', profile().name + ': ' + text);
}

function limitRow(row) {
  const value = valueOf('limits', row.key);
  const commit = next => {
    problem = '';
    setValue('limits', row.key, next);
    announce(row.name + ' ' + row.text(next));
    render();
  };
  let control;
  if (row.numeric) {
    control = agentNumber(row, value, commit, message => {
      problem = message;
      announce(message);
      renderFrame();
    });
  } else {
    const select = el('select');
    select.dataset.key = 'limit-' + row.key;
    select.setAttribute('aria-label', row.name);
    for (const [n, label] of limitChoices(row, value)) {
      select.append(new Option(label, n, false, n === value));
    }
    select.addEventListener('change', () => {
      select.focus({ preventScroll: true });
      commit(Number(select.value));
    });
    control = group('amount', select, icon('down'));
  }
  const name = group('grow', el('strong', '', row.name));
  if (differs('limits', row.key)) name.append(fromProfile(row.text(profile().limits[row.key])));
  const line = el('label', 'row limit');
  line.append(name, control);
  return line;
}

function tierRow(tier) {
  const models = levelNames(tier);
  return unfolding('tier-' + tier, [strength(tier), group('grow', el('strong', '', roles[tier]),
    el('span', 'small', models.join(', ') || 'No models yet'))], () => {
    const jobs = Object.keys(profile().kinds).filter(kind => !ownModels(kind) && valueOf('kinds', kind) === tier);
    return el('p', 'tier-info', taglines[tier] + '. ' + (jobs.length ? list(jobs.map(taskName).sort()) : 'No tasks assigned') + '.');
  });
}

function jobRow(kind) {
  const level = valueOf('kinds', kind);
  const name = group('grow', el('span', '', taskName(kind)));
  const own = ownModels(kind);
  if (own) {
    return group('job own', name, el('span', 'small',
      own.length ? [own[0].name, nextModels(own)].filter(Boolean).join(', ') : 'No matching provider selected'));
  }
  const row = group('job', name);
  let spoken = taskName(kind);
  if (differs('kinds', kind)) {
    const usual = roles[profile().kinds[kind]];
    name.append(fromProfile(usual));
    spoken += ', changed, ' + profile().name + ': ' + usual;
  }
  row.setAttribute('role', 'radiogroup');
  row.setAttribute('aria-label', spoken);
  for (const tier of tiers) {
    const radio = input('radio', 'job-' + kind + '-' + tier, tier === level, () => {
      setValue('kinds', kind, tier);
      render();
    });
    radio.name = 'job-' + kind;
    radio.setAttribute('aria-label', roles[tier]);
    const cell = el('label');
    cell.title = roles[tier];
    cell.append(radio);
    row.append(cell);
  }
  return row;
}

function jobsTable() {
  const head = group('job job-head', el('span'), ...tiers.map(tier => el('span', '', roles[tier])));
  head.setAttribute('aria-hidden', 'true'); // each choice says its own level
  const { kinds } = profile();
  const order = Object.keys(kinds).filter(kind => tiers.includes(kinds[kind]))
    .sort((a, b) => taskName(a).localeCompare(taskName(b), 'en'));
  return [heading('Task assignments'), el('p', 'hint', 'Ultrahard jobs use Frontier unless the task has its own model list.'),
    group('jobs', head, ...order.map(jobRow))];
}

function agentRow(cli) {
  const { changes = [], reason, state } = cli;
  const provider = hosts[cli.cli]?.provider;
  const name = group('grow', el('strong', '', agentName(cli)));
  if (state === 'needs_you' && reason) name.append(el('span', 'small said', reason));
  const parts = [name, status(state === 'ready' ? ['check', 'good', 'Ready']
    : state === 'needs_you' ? ['you', 'attention', 'Needs you'] : ['add', 'quiet', 'Will connect'])];
  if (provider) parts.unshift(providerLogo(provider));
  if (!changes.length) return group('row', ...parts);
  return unfolding('cli-' + cli.cli, parts, () => {
    const what = el('ul', 'said');
    what.append(...changes.map(change => el('li', '', change)));
    return what;
  });
}

function instructionsRow() {
  if (check.status === 'conflicts') return reviewButton();
  const name = group('grow', el('strong', '', 'Instructions'));
  const busy = check.status === 'working';
  if (busy) name.append(el('span', 'small', 'If you finish now, Swarmyard skips this check.'));
  const result = check.status === 'clean' ? 'No changes' : 'Not checked';
  return group('row', name, busy ? atWork('Checking…') : el('span', 'value', result));
}

function setupPage() {
  const title = group('title-row');
  const current = currentValues();
  if (snapshot.first === false && current.some(([part, key, value]) => valueOf(part, key) !== value)) {
    title.append(button('use-current', 'link', 'Use current settings', () => {
      for (const [part, key, value] of current) setValue(part, key, value);
      announce('Your current settings are used.');
      render();
    }));
  }
  if (anyDiffers()) {
    title.append(button('reset', 'link', 'Reset to mode', () => {
      delete adjusted[chosen];
      announce('Reset to ' + profile().name + '.');
      render();
    }));
  }
  const there = agents();
  const selected = Object.entries(choices()).filter(([, on]) => on).map(([name, choice]) =>
    isLocal(name) ? toolName(name) + ' (' + localModelName(name, choice) + ')' : toolName(name));
  const jobs = button('jobs', 'row press', '', () => openDetail('jobs'));
  jobs.append(el('strong', 'grow', 'Task assignments'),
    el('span', 'value', count(Object.keys(profile().kinds).length, 'task', 'tasks')), icon('next'));
  return [
    hero('Review your setup', profile().name + ' mode. ' + (there.length
      ? instructionReader(snapshot.picker) : 'Change any setting before connecting your apps.')),
    cardPicker(chosenCard || snapshot.card || {}, card => {
      chosenCard = card;
      render();
    }),
    section('Swarm limits', title, ...limitRows.map(limitRow)),
    section('Model levels', group('levels', ...tiers.map(tierRow)), jobs),
    section('Providers', el('p', 'hint', list(selected) || 'None selected')),
    section('Apps to connect', ...there.map(agentRow), instructionsRow(),
      el('p', 'hint', there.length ? 'Swarmyard backs up settings before connecting each app.'
        : selected.length ? 'No app to connect yet. You can start swarms from the command line.'
          : 'You can run setup again after installing a coding app.')),
  ];
}

// --- The end

const examples = [
  'Review this project for bugs, just swarm it',
  'Find the slowest pages and fix them, just swarm it',
  'Write the missing tests, just swarm it',
];
let copied = -1; // the example last copied

// The old way to copy: it needs no permission and says whether it worked.
function copy(text) {
  const box = el('textarea', 'copying');
  box.value = text;
  document.body.append(box);
  box.select();
  const worked = document.execCommand('copy');
  box.remove();
  return worked;
}

function exampleRow(text, index) {
  const row = button('example-' + index, 'row press', '', () => {
    copied = copy(text) ? index : -1;
    announce(copied < 0 ? 'It could not be copied.' : 'Copied.');
    render('example-' + index);
  });
  row.append(el('span', 'grow said', text), copied === index ? status(['check', 'good', 'Copied']) : el('span', 'value', 'Copy'));
  return row;
}

function updatePage() {
  return [hero('Review your instructions', 'Your settings are saved. Swarmyard will wait for your choice before connecting your apps.'),
    section('Proposed changes', instructionReview(snapshot.review))];
}

function donePage() {
  const there = agents();
  const ready = there.filter(c => c.state === 'ready');
  const open = there.filter(c => c.state !== 'ready');
  if (!there.length) {
    return [hero('Your choices are saved', 'To start a swarm from a coding app, install ' + list(Object.values(hosts).map(h => h.name), 'or') +
      ', then choose “Run setup again” in Swarmyard’s settings.'), ...updateNotes(setupNotes)];
  }
  const parts = [hero(open.length ? 'Almost ready' : 'Your apps are connected',
    ready.length ? 'Restart open sessions so they pick up Swarmyard.' : 'Check the remaining steps for each app.')];
  parts.push(...updateNotes(setupNotes));
  parts.push(section(open.length ? 'Your apps' : 'Connected apps', group('rows', ...there.map(cli => {
    const isReady = cli.state === 'ready';
    const name = group('grow', el('strong', '', agentName(cli)));
    if (!isReady) name.append(el('span', 'small said', cli.reason || 'Open Swarmyard to see what is missing.'));
    return group('row', ...(hosts[cli.cli] ? [providerLogo(hosts[cli.cli].provider)] : []), name,
      isReady ? group('connected', el('span', 'value', 'Connected'), icon('check')) : status(['you', 'attention', 'Needs you']));
  }))));
  if (ready.length) {
    parts.push(section('Try a request in your project', group('examples', ...examples.map(exampleRow)),
      el('p', 'hint', 'Add “just swarm it” to a request in your coding app. Follow the run in Swarm.')));
  }
  return parts;
}

// --- Drawing

function find(key) {
  return key && [...document.querySelectorAll('[data-key]')].find(node => node.dataset.key === key);
}

// Draws the page as the user left it. `focus` names the control to go to.
function render(focus) {
  const from = focus || document.activeElement?.dataset?.key;
  const scroll = main.scrollTop;
  const view = finishing === 'done' ? 'done' : snapshot?.review ? 'update' : detail || page;
  const isNew = view !== shownPage;
  shownPage = view;
  const draw = { 0: welcomePage, 1: profilePage, 2: setupPage, review: reviewPage, jobs: jobsTable, update: updatePage, done: donePage }[view];
  document.body.classList.toggle('assigning', view === 'jobs');
  content.replaceChildren(group(isNew ? 'page enter' : 'page', ...draw()));
  content.inert = finishing === 'working';
  renderFrame();
  main.scrollTop = isNew ? 0 : scroll;
  if (isNew && !focus) content.querySelector('h1').focus({ preventScroll: true });
  else if (from) (find(from) || content.querySelector('h1')).focus({ preventScroll: !isNew });
}

// The bars above and below the page.
function renderFrame() {
  const working = finishing === 'working';
  const done = finishing === 'done';
  const reviewing = !!snapshot?.review && !done;
  $('#keep').hidden = !reviewing || working;
  backButton.hidden = !page || done || !!detail || reviewing;
  backButton.disabled = working;
  recheckButton.hidden = detail !== 'review';
  recheckButton.disabled = check.status === 'working';
  $('#where').textContent = working ? 'Saving your choices…' : done || reviewing ? '' : page + 1 + ' of 3';
  const next = done ? 'Done' : reviewing ? 'Apply' : detail === 'jobs' || (detail && page === 2) ? 'Back to setup'
    : problem && (!snapshot || finishing === 'failed') ? 'Try again' : page === 2 ? 'Finish setup' : 'Continue';
  nextButton.replaceChildren(...(working ? [el('span', 'ring'), 'Setting up…'] : [next]));
  nextButton.setAttribute('aria-disabled', String(working || (!snapshot && !problem)
    || (detail === 'review' && check.status === 'working')));
  if (problemBox.textContent !== problem) problemBox.textContent = problem;
  problemBox.hidden = !problem;
}

// News from outside must not replace a button between press and release.
let pressed = false;
let stale = false;
function redraw() {
  if (pressed) stale = true;
  else render();
}

function released() {
  setTimeout(() => {
    pressed = false;
    if (stale) render();
    stale = false;
  });
}

// --- Commands

// Async, so that a missing bridge is an error like any other.
async function call(command, args) {
  return bridge.core.invoke(command, args);
}

async function load() {
  const mine = ++loads;
  problem = '';
  redraw();
  try {
    const got = await call('onboarding_snapshot');
    if (mine !== loads) return;
    if (!got?.profiles?.length) throw 'The profiles could not be read.';
    snapshot = got;
    if (got.review) { page = 2; detail = ''; }
    applyTheme(got.theme);
    if (!picked || !profile()) {
      chosen = got.profiles.some(p => p.id === got.suggested) ? got.suggested : got.profiles[0].id;
    }
  } catch (error) {
    if (mine !== loads) return;
    problem = String(error);
  }
  redraw();
}

async function runCheck() {
  if (!snapshot || check.status === 'working') return;
  check = { status: 'working', edits: [] };
  redraw();
  try {
    const got = await call('onboarding_check', { picker: snapshot.picker || null });
    check = { ...got, edits: got.edits || [] };
    if (check.status === 'conflicts' && !check.edits.length) check.status = 'skipped';
  } catch (error) {
    check = { status: 'failed', message: String(error), edits: [] };
    await load();
  }
  if (detail === 'review' && check.status !== 'conflicts') detail = '';
  announce({
    clean: 'Your instructions fit.',
    conflicts: 'Your instructions: ' + count(check.edits.length, 'thing to change', 'things to change') + '.',
    failed: 'The check of your instructions did not finish.',
  }[check.status] || 'Your instructions were not checked.');
  redraw();
}

async function finish(choice) {
  if (finishing === 'working') return;
  const action = updateAction(snapshot, choice);
  finishing = 'working';
  problem = '';
  render();
  announce(choice ? 'Saving your choice…' : 'Checking your apps…');
  nextButton.focus({ preventScroll: true }); // the page itself is locked now
  const limits = Object.fromEntries(limitRows.map(row => [row.key, valueOf('limits', row.key)]));
  try {
    const result = await call('onboarding_finish', { profile: chosen, providers: choices(), card: chosenCard, limits,
      kinds: { ...changesOf('kinds') }, instructions: { action, edits: check.status === 'conflicts' ? selectedEdits() : [] } });
    setupNotes = result?.notices || [];
    snapshot.review = result?.review;
    if (snapshot.review) {
      finishing = '';
      return redraw();
    }
  } catch (error) {
    const current = await call('onboarding_snapshot').catch(() => null);
    snapshot.review = current?.review;
    if (current) {
      snapshot.picker = current.picker;
      snapshot.clis = current.clis;
    }
    finishing = 'failed';
    problem = String(error);
    return redraw();
  }
  // Only a new look tells whether an app still needs the user.
  const after = await call('onboarding_snapshot').catch(() => null);
  if (after?.profiles?.length) snapshot = after;
  finishing = 'done';
  redraw();
}

async function close() {
  try {
    await call('onboarding_close');
    if (finishing === 'done' || snapshot?.review) return; // a new start follows when it is opened again
    page = 0;
    detail = '';
    leaveProblem();
  } catch (error) {
    problem = String(error);
  }
  render();
}

// An error of Finish belongs to the last page only.
function leaveProblem() {
  if (finishing !== 'failed') return;
  finishing = '';
  problem = '';
}

function forward() {
  if (nextButton.getAttribute('aria-disabled') === 'true') return;
  if (finishing === 'done') return close();
  if (snapshot?.review) return finish('apply');
  if (detail === 'jobs' || (detail && page === 2)) return backToPage();
  detail = '';
  if (!snapshot) return load();
  if (page === 2) return finish();
  problem = '';
  page += 1;
  render();
}

// The window was opened again: what was chosen stays, unless it was finished.
function reopened() {
  if (finishing === 'working' || snapshot?.review) return;
  if (finishing === 'done') {
    finishing = '';
    page = 0;
    copied = -1;
    picked = false;
    chosenCard = null;
    adjusted = {};
    opened.clear();
    accepted.clear();
    providerChoices.clear();
    pickedLocal = undefined;
  }
  leaveProblem();
  if (check.status !== 'working') check = { status: 'waiting', edits: [] };
  load();
}

$('#keep').addEventListener('click', () => finish('keep'));
nextButton.addEventListener('click', forward);
recheckButton.addEventListener('click', runCheck);
backButton.addEventListener('click', () => {
  page -= 1;
  leaveProblem();
  render();
});
main.addEventListener('scroll', () => document.body.classList.toggle('scrolled', main.scrollTop > 0));
// Moving the window swallows the release, so only a press on a control counts.
document.addEventListener('mousedown', event => { pressed = !!event.target.closest('button, label, input, select'); });
document.addEventListener('mouseup', released);
window.addEventListener('blur', released);
// Return is the main action, except on a control that uses it itself.
document.addEventListener('keydown', event => {
  if (event.key === 'Escape' && detail) return backToPage();
  if (event.key !== 'Enter' || event.repeat || event.metaKey || event.ctrlKey || event.altKey) return;
  if (snapshot?.review || event.target.closest?.('button, select')) return;
  event.preventDefault();
  forward();
});

async function start() {
  load();
  try {
    await bridge.event.listen('theme-changed', event => applyTheme(event.payload));
    await bridge.event.listen('onboarding', reopened);
  } catch (error) {
    problem ||= String(error);
    redraw();
  }
}
start();
