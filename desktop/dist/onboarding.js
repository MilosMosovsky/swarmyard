'use strict';

// The onboarding window: three pages and an end. Everything the user chose is
// kept in the variables below, so a page can be drawn again at any time.

const taglines = {
  light: 'Cheap and fast',
  standard: 'Everyday work',
  frontier: 'The hardest jobs',
};
const planNames = { claude: 'Claude', codex: 'ChatGPT', antigravity: 'Gemini' };
const jobNames = {
  mechanical: 'Mechanical edits',
  docs: 'Documentation',
  ui: 'Interface design',
  review: 'Code review',
  scientific: 'Scientific work',
  critique: 'Visual review',
  image: 'Images',
};
const limitRows = [
  { key: 'at_once', name: 'Agents at work at once', min: 1, max: 8, step: 1, text: String },
  { key: 'agents', name: 'Agents in one swarm', min: 1, max: 40, step: 1, text: String },
  { key: 'hours', name: 'Longest run', min: 0.5, max: 6, step: 0.5, text: hoursText },
  { key: 'weekly_share', name: 'Most of your week one swarm may use', min: 1, max: 100, step: 5, text: n => n + '%' },
];

const main = $('main');
const problemBox = $('#problem');
const backButton = $('#back');
const nextButton = $('#next');
const laterButton = $('#later');

let snapshot = null;
let loads = 0; // only the last one asked for counts
let page = 0;
let shownPage = null;
let chosen = ''; // the profile
let picked = false; // the user chose it, so a new suggestion leaves it alone
let adjusted = {}; // profile -> what the user changed in it
let check = { status: 'waiting', edits: [] };
let accepted = new Set(); // indexes into check.edits
const opened = new Set(); // the rows that are unfolded
let finishing = ''; // '', 'working', 'failed', 'done'
let problem = '';

// --- Words

function hoursText(hours) {
  if (hours < 1) return Math.round(hours * 60) + ' minutes';
  return hours === 1 ? '1 hour' : hours + ' hours';
}

function list(items, last = 'and') {
  if (items.length < 2) return items.join('');
  return items.slice(0, -1).join(', ') + ' ' + last + ' ' + items.at(-1);
}

function count(number, one, many) {
  return number + ' ' + (number === 1 ? one : many);
}

function jobName(kind) {
  return jobNames[kind] || label(kind);
}

function agentName(cli) {
  return hosts[cli.cli]?.name || cli.cli;
}

function appOf(provider) {
  return Object.values(hosts).find(host => host.provider === provider)?.name || '';
}

function planOf(provider) {
  const name = planNames[provider.name] || label(provider.name);
  const plan = label(provider.plan);
  if (!plan) return name;
  return plan.toLowerCase().startsWith(name.toLowerCase()) ? plan : name + ' ' + plan;
}

// --- What was found and chosen

function installed() {
  return (snapshot?.providers || []).filter(p => p?.installed);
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

function button(key, classes, text, click) {
  const b = el('button', classes, text);
  b.dataset.key = key;
  b.addEventListener('click', () => {
    b.focus({ preventScroll: true }); // WebKit doesn't focus a clicked button.
    click();
  });
  return b;
}

function input(type, key, checked, change) {
  const node = el('input');
  node.type = type;
  node.checked = checked;
  node.dataset.key = key;
  node.addEventListener('change', () => change(node.checked));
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
  head.append(...parts, icon(isOpen ? 'up' : 'down'));
  return isOpen ? group('', head, inside()) : head;
}

function logoMark() {
  const mark = el('span', 'mark');
  mark.setAttribute('aria-hidden', 'true');
  return mark;
}

function announce(text) {
  $('#announce').textContent = text;
}

// --- Page 1: welcome

function providerRow(name) {
  const found = installed().find(p => p.name === name);
  const row = group('row' + (found ? '' : ' absent'), providerLogo(name),
    group('grow', el('strong', '', planNames[name]), el('span', 'small', appOf(name))));
  row.append(el('span', 'value', !found ? 'Not installed' : label(found.plan) || 'Plan not known'));
  return row;
}

function plansSection() {
  if (!snapshot) return section('Your plans', problem ? el('p', 'hint', 'They could not be read.') : atWork('Looking for your plans…'));
  const node = section('Your plans', group('rows', ...providers.map(providerRow)));
  if (!installed().length) {
    const again = button('look-again', 'link', 'Look again', load);
    node.append(el('p', 'hint', 'Install at least one of these apps and sign in. You can also go on and do that later.'), again);
  }
  return node;
}

function changeItem(edit, index) {
  const tick = input('checkbox', 'edit-' + index, accepted.has(index), on => {
    if (on) accepted.add(index);
    else accepted.delete(index);
    render();
  });
  const why = el('label', 'why');
  why.append(tick, el('span', '', edit.why || 'This gets in the way of Swarmyard.'));
  const texts = el('dl');
  texts.append(el('dt', '', 'Now'), el('dd', '', edit.old), el('dt', '', 'After'),
    edit.new?.trim() ? el('dd', '', edit.new) : el('dd', 'gone', 'This text is taken out.'));
  return group('change', why, el('p', 'path', edit.file), texts);
}

function checkResult() {
  const { status: state, message, edits } = check;
  const by = check.by ? 'Checked by ' + check.by + '.' : '';
  const said = (...texts) => el('p', 'hint said', texts.filter(Boolean).join(' '));
  if (state === 'conflicts') {
    const total = count(edits.length, 'thing to change', 'things to change');
    const row = unfolding('check', [group('grow', status(['edit', 'attention', total])),
      el('span', 'value', accepted.size + ' of ' + edits.length + ' selected')],
    () => group('changes', ...edits.map(changeItem)));
    return [group('rows', row),
      said('Selected changes are made when you finish. A backup of each file is kept.', by),
      button('check-again', 'link', 'Check again', runCheck)];
  }
  const again = text => button('check-again', 'link', text, runCheck);
  if (state === 'clean') return [status(['check', 'good', 'They fit']), said('Nothing to change.', by)];
  if (state === 'skipped') return [status(['remove', 'quiet', 'Not checked']), said(message), again('Check again')];
  if (state === 'failed') {
    return [status(['you', 'attention', 'The check did not finish']),
      said(message, 'You can go on without it.'), again('Try again')];
  }
  const who = snapshot?.picker?.label;
  return [atWork('Checking…'),
    said((who ? who + ' looks' : 'Swarmyard looks') + ' for anything that gets in the way. ' +
      'This can take a minute, and you can go on.')];
}

function welcomePage() {
  return [
    group('hero', logoMark(), heading('Welcome to Swarmyard'),
      el('p', 'lead', 'Your Claude, ChatGPT and Gemini plans work as one team, and each job goes to the right model.')),
    plansSection(),
    section('Your instructions for coding agents', ...checkResult()),
  ];
}

// --- Page 2: a profile

function suggestedReason() {
  const there = installed();
  const large = there.filter(p => p.size >= 2);
  const from = large.length ? large : there;
  const name = snapshot.profiles.find(p => p.id === snapshot.suggested)?.name;
  return from.length ? name + ' fits what you have: ' + list(from.map(planOf)) + '.' : 'A careful start until a plan is found.';
}

// The profiles come smallest first, as the levels do, so they share the bars.
function profileCard(each, index) {
  const { at_once, agents: total, hours, weekly_share } = each.limits;
  const radio = input('radio', 'profile-' + each.id, each.id === chosen, () => {
    chosen = each.id;
    picked = true;
    render();
  });
  radio.name = 'profile';
  const fact = (value, text) => group('fact', el('strong', '', value), el('span', '', text));
  const card = el('label', 'card');
  const top = group('card-top', strength(tiers[index]));
  if (each.id === snapshot.suggested) top.append(el('span', 'tag', 'Suggested'));
  card.append(radio, top, el('strong', 'card-name', each.name), el('p', 'small', each.about),
    group('facts', fact(String(at_once), at_once === 1 ? 'agent at once' : 'agents at once'), fact(String(total), 'in one swarm'),
      fact(hoursText(hours), 'at most'), fact(weekly_share + '%', 'of your week')));
  return card;
}

// The models a job has of its own, whatever its level; undefined when it has none.
function ownModels(kind) {
  return snapshot.own?.[kind];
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
    rows.get(key).jobs.push(jobName(kind));
  }
  return [...rows.values()].map(({ models, jobs }) => group('row tier',
    models.length ? providerLogo(models[0].provider) : icon('you'),
    group('grow', group('tier-name', el('strong', '', models[0]?.name || 'Not possible yet'),
      el('span', 'small', models.length ? nextModels(models) : 'Needs Codex or Antigravity')),
    el('p', '', list(jobs.sort())))));
}

// Which jobs the chosen profile gives to each level, strongest first.
function jobsByLevel() {
  const { kinds } = profile();
  return [...tiers].reverse().map(tier => {
    const jobs = Object.keys(kinds).filter(kind => kinds[kind] === tier && !ownModels(kind)).map(jobName).sort();
    const models = (snapshot.levels?.[tier] || []).filter(Boolean);
    return group('row tier', strength(tier), group('grow',
      group('tier-name', el('strong', '', roles[tier]), el('span', 'small', models.join(', ') || 'No models yet')),
      el('p', '', jobs.length ? list(jobs) : 'Nothing')));
  });
}

function profilePage() {
  const cards = group('cards', ...snapshot.profiles.map(profileCard));
  cards.setAttribute('role', 'radiogroup');
  cards.setAttribute('aria-label', 'Profile');
  return [
    heading('How much should it do?'),
    el('p', 'lead', suggestedReason()),
    cards,
    section('Who does what', group('rows', ...jobsByLevel(), ...jobsByModel())),
  ];
}

// --- Page 3: the setup

function fromProfile(text) {
  return el('span', 'differs', profile().name + ': ' + text);
}

function stepLimit(row, up) {
  const now = valueOf('limits', row.key) / row.step;
  const next = (up ? Math.floor(now + 1e-9) + 1 : Math.ceil(now - 1e-9) - 1) * row.step;
  const value = Math.min(row.max, Math.max(row.min, next));
  setValue('limits', row.key, value);
  announce(row.name + ': ' + row.text(value));
  render();
}

function limitRow(row) {
  const value = valueOf('limits', row.key);
  const stepper = (up, atEnd) => {
    const b = button((up ? 'more-' : 'less-') + row.key, 'step', '', () => { if (!atEnd) stepLimit(row, up); });
    b.setAttribute('aria-label', (up ? 'Increase: ' : 'Decrease: ') + row.name);
    b.setAttribute('aria-disabled', String(atEnd));
    b.append(icon(up ? 'add' : 'remove'));
    return b;
  };
  const name = group('grow', el('span', '', row.name));
  if (differs('limits', row.key)) name.append(fromProfile(row.text(profile().limits[row.key])));
  const control = group('stepper', stepper(false, value <= row.min), el('span', 'amount', row.text(value)),
    stepper(true, value >= row.max));
  control.setAttribute('role', 'group');
  control.setAttribute('aria-label', row.name + ': ' + row.text(value));
  return group('row', name, control);
}

function tierRow(tier) {
  const models = (snapshot.levels?.[tier] || []).filter(Boolean);
  return group('row tier', strength(tier), group('grow',
    group('tier-name', el('strong', '', roles[tier]), el('span', 'small', taglines[tier])),
    el('p', '', models.join(', ') || 'No models yet')));
}

function jobRow(kind) {
  const level = valueOf('kinds', kind);
  const name = group('grow', el('span', '', jobName(kind)));
  const own = ownModels(kind);
  if (own) {
    return group('job own', name, el('span', 'small',
      own.length ? [own[0].name, nextModels(own)].filter(Boolean).join(', ') : 'Needs Codex or Antigravity'));
  }
  const row = group('job', name);
  let spoken = jobName(kind);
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
  // Strongest first, in the profile's order: a row stays put when it changes.
  const { kinds } = profile();
  const order = Object.keys(kinds).filter(kind => tiers.includes(kinds[kind])).sort((a, b) =>
    !!ownModels(a) - !!ownModels(b) || tiers.indexOf(kinds[b]) - tiers.indexOf(kinds[a]) || jobName(a).localeCompare(jobName(b), 'en'));
  return group('jobs', head, ...order.map(jobRow));
}

function agentRow(cli) {
  const { changes = [], reason, state } = cli;
  const provider = hosts[cli.cli]?.provider;
  const name = group('grow', el('span', '', agentName(cli)));
  if (state === 'needs_you' && reason) name.append(el('span', 'small said', reason));
  const parts = [name, status(state === 'ready' ? ['check', 'good', 'Ready']
    : state === 'needs_you' ? ['you', 'attention', 'Needs you'] : ['add', 'quiet', 'Will be set up'])];
  if (provider) parts.unshift(providerLogo(provider));
  if (!changes.length) return group('row', ...parts);
  return unfolding('cli-' + cli.cli, parts, () => {
    const what = el('ul', 'said');
    what.append(...changes.map(change => el('li', '', change)));
    return what;
  });
}

function instructionsRow() {
  const name = group('grow', el('span', '', 'Your instructions'));
  if (check.status === 'conflicts') {
    const row = button('review', 'row press', '', () => {
      opened.add('check');
      page = 0;
      leaveProblem();
      render('check');
    });
    row.append(name, el('span', 'value', accepted.size + ' of ' + count(check.edits.length, 'change', 'changes')), icon('next'));
    return row;
  }
  const busy = check.status === 'working' || check.status === 'waiting';
  if (busy) name.append(el('span', 'small', 'If you finish now, they stay as they are.'));
  return group('row', name, busy ? atWork('Checking…') : el('span', 'value', 'No changes'));
}

function setupPage() {
  const title = group('title-row', heading('Your setup'));
  const current = currentValues();
  if (snapshot.first === false && current.some(([part, key, value]) => valueOf(part, key) !== value)) {
    title.append(button('use-current', 'link', 'Use current settings', () => {
      for (const [part, key, value] of current) setValue(part, key, value);
      announce('Your current settings are used.');
      render();
    }));
  }
  if (anyDiffers()) {
    title.append(button('reset', 'link', 'Reset to profile', () => {
      delete adjusted[chosen];
      announce('Reset to ' + profile().name + '.');
      render();
    }));
  }
  const who = snapshot.picker?.label;
  const there = agents();
  return [
    title,
    el('p', 'lead', 'Based on ' + profile().name + '. You can change all of it later in Config.'),
    section('Limits', group('rows', ...limitRows.map(limitRow))),
    section('Levels of models', group('rows', ...tiers.map(tierRow)),
      el('p', 'hint', who ? who + ' picks a model for each job from these levels.' : 'Each job gets a model from these levels.')),
    section('Which job gets which level', jobsTable(),
      el('p', 'hint', 'A very hard job always gets the strongest level, unless it has models of its own.')),
    section('What will be set up', group('rows', ...there.map(agentRow), instructionsRow()),
      el('p', 'hint', there.length ? 'Swarmyard adds itself to the settings of these apps and keeps a backup.'
        : 'No coding agent was found on this Mac. Your choices are saved, and you can run setup again later.')),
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

function donePage() {
  const there = agents();
  const ready = there.filter(c => c.state === 'ready');
  const open = there.filter(c => c.state !== 'ready');
  const parts = [group('hero', logoMark(), heading(!there.length ? 'Your choices are saved' : open.length ? 'Almost ready' : 'Swarmyard is ready'))];
  if (!there.length) {
    parts[0].append(el('p', 'lead', 'Install ' + list(Object.values(hosts).map(h => h.name), 'or') +
      ', then choose “Run setup again” in Swarmyard’s settings.'));
    return parts;
  }
  if (ready.length) {
    parts[0].append(el('p', 'lead', 'Restart the sessions you have open, so they notice it.'));
  }
  parts.push(section('Your apps', group('rows', ...there.map(cli => {
    const isReady = cli.state === 'ready';
    const name = group('grow', el('span', '', agentName(cli)));
    if (!isReady) name.append(el('span', 'small said', cli.reason || 'Open Swarmyard to see what is missing.'));
    return group('row', ...(hosts[cli.cli] ? [providerLogo(hosts[cli.cli].provider)] : []), name,
      status(isReady ? ['check', 'good', 'Ready'] : ['you', 'attention', 'Needs you']));
  }))));
  if (ready.length) {
    parts.push(section('Try one in your project', group('rows', ...examples.map(exampleRow)),
      el('p', 'hint', '“Just swarm it” at the end starts a swarm. Watch it in the floating card or from the menu bar.')));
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
  const view = finishing === 'done' ? 'done' : page;
  const isNew = view !== shownPage;
  shownPage = view;
  const parts = [welcomePage, profilePage, setupPage][page];
  content.replaceChildren(group(isNew ? 'page enter' : 'page', ...(view === 'done' ? donePage() : parts())));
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
  backButton.hidden = !page || done;
  backButton.disabled = working;
  laterButton.hidden = working || done;
  $('#where').textContent = done ? '' : working ? 'This can take up to 30 seconds' : page + 1 + ' of 3';
  nextButton.replaceChildren(...(working ? [el('span', 'ring'), 'Setting up…']
    : [done ? 'Done' : problem && (!snapshot || finishing === 'failed') ? 'Try again' : page === 2 ? 'Finish' : 'Continue']));
  nextButton.setAttribute('aria-disabled', String(working || (!snapshot && !problem)));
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
  if (check.status === 'working') return;
  check = { status: 'working', edits: [] };
  accepted = new Set();
  redraw();
  try {
    const got = await call('onboarding_check');
    check = { ...got, edits: got.edits || [] };
    if (check.status === 'conflicts' && !check.edits.length) check.status = 'skipped';
  } catch (error) {
    check = { status: 'failed', message: String(error), edits: [] };
  }
  if (check.status === 'conflicts') accepted = new Set(check.edits.keys());
  announce({
    clean: 'Your instructions fit.',
    conflicts: 'Your instructions: ' + count(check.edits.length, 'thing to change', 'things to change') + '.',
    failed: 'The check of your instructions did not finish.',
  }[check.status] || 'Your instructions were not checked.');
  redraw();
}

async function finish() {
  finishing = 'working';
  problem = '';
  render();
  nextButton.focus({ preventScroll: true }); // the page itself is locked now
  const limits = Object.fromEntries(limitRows.map(row => [row.key, valueOf('limits', row.key)]));
  try {
    await call('onboarding_finish', { profile: chosen, limits, kinds: { ...changesOf('kinds') },
      edits: check.status === 'conflicts' ? [...accepted].sort((a, b) => a - b) : [] });
  } catch (error) {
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
    if (finishing === 'done') return; // a new start follows when it is opened again
    page = 0;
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
  if (!snapshot) return load();
  if (page === 2) return finish();
  problem = '';
  page += 1;
  render();
}

// The window was opened again: what was chosen stays, unless it was finished.
function reopened() {
  if (finishing === 'working') return;
  if (finishing === 'done') {
    finishing = '';
    page = 0;
    picked = false;
    adjusted = {};
    opened.clear();
    if (check.status !== 'working') check = { status: 'waiting', edits: [] };
  }
  leaveProblem();
  load();
  // The files may have changed since.
  if (check.status !== 'working') runCheck();
}

// The check costs a little, so it waits until the window is seen.
function seen() {
  if (!document.hidden && check.status === 'waiting' && finishing !== 'done') runCheck();
}

nextButton.addEventListener('click', forward);
laterButton.addEventListener('click', close);
backButton.addEventListener('click', () => {
  page -= 1;
  leaveProblem();
  render();
});
main.addEventListener('scroll', () => document.body.classList.toggle('scrolled', main.scrollTop > 0));
// Moving the window swallows the release, so only a press on a control counts.
document.addEventListener('mousedown', event => { pressed = !!event.target.closest('button, label, input'); });
document.addEventListener('mouseup', released);
window.addEventListener('blur', released);
document.addEventListener('visibilitychange', seen);
// Return is the main action, except on a control that uses it itself.
document.addEventListener('keydown', event => {
  if (event.key !== 'Enter' || event.repeat || event.metaKey || event.ctrlKey || event.altKey) return;
  if (event.target.closest?.('button')) return;
  event.preventDefault();
  forward();
});

async function start() {
  load();
  seen();
  try {
    await bridge.event.listen('onboarding', reopened);
  } catch (error) {
    problem ||= String(error);
    redraw();
  }
}
start();
