'use strict';

const dwell = 5000;
const farewell = 8000;
// Long enough to come back after slipping off the edge.
const grace = 300;
const reduce = matchMedia('(prefers-reduced-motion: reduce)');
let entries = new Map();
let expandedUntil = 0;
let hovering = false;
let hoverTimer, deadline;
let received = false;
// The card about coding agents that are not set up, and how far setting up is.
let setup = null;
let setupStep = 'asked';
let setupError = '';
// The question about a new model, and how far the answer is.
let offer = null;
let offerStep = 'asked';
let offerError = '';
// Which mode is on, and what the app has to say about the pace, oldest first.
let modes = null;
let notices = [];
let noticeError = '';
// Until when a notice that asks nothing stays, by its number.
const noticeEnds = new Map();
const noticeTime = 20000;

async function invoke(command, args) {
  try {
    await bridge.core.invoke(command, args);
  } catch (error) {
    console.error(command, error);
  }
}

function accept(data) {
  received = true;
  syncClock(data.now);
  const next = new Map();
  const time = Date.now();
  for (const sent of data.groups) {
    // An agent gets its row when it joins, not when it is planned.
    const agents = sent.agents.filter(agent => agent.state !== 'waiting');
    const item = { ...sent, agents, waiting: sent.agents.length - agents.length };
    // The same task of the same project keeps its place, however often it is started.
    let key = JSON.stringify([item.kind, item.project, item.name]);
    // Two at once can share a name.
    if (next.has(key)) key += item.id;
    const old = entries.get(key);
    // Closed means this start of it; the next one shows again.
    const entry = { key, item, closed: old?.closed && old.item.id === item.id, expires: old?.expires };
    next.set(key, entry);
    if (entry.closed) continue;
    if (isOpen(item)) {
      entry.expires = null;
      // Opens by itself when work starts, and when an agent joins or ends.
      const started = item.state === 'running' && old?.item.state !== 'running';
      const moved = agents.some(agent => {
        const before = old?.item.agents.find(a => a.id === agent.id);
        return !before || (before.state === 'running' && agent.state !== 'running');
      });
      if (started || moved) expandedUntil = time + dwell;
    } else if (item.state === 'failed' || item.agents.some(a => a.state === 'failed')) {
      // Opens once, then waits as a pill: a failure must not go unseen.
      if (entry.expires !== Infinity) expandedUntil = time + farewell;
      entry.expires = Infinity;
    } else if (!entry.expires || entry.expires === Infinity) {
      entry.expires = time + farewell;
      expandedUntil = entry.expires;
    }
  }
  entries = next;
  refresh();
}

function acceptSetup(card) {
  // What comes while setting up is told when that has ended.
  setup = card || (setupStep !== 'asked' && setup ? { ...setup, clis: [] } : null);
  refresh();
}

async function runSetup() {
  setupStep = 'running';
  setupError = '';
  refresh();
  try {
    await bridge.core.invoke('sync_clis', { cli: null });
    setupStep = 'done';
  } catch (error) {
    setupError = String(error);
    setupStep = 'failed';
  }
  refresh();
}

async function closeSetup() {
  // What was set up is not put aside: it may go out of date again.
  if (setup) await invoke('setup_close', { key: setup.clis.length ? setup.key : null });
  setup = null;
  setupStep = 'asked';
  refresh();
}

function setupSection() {
  const { fresh, clis } = setup;
  const names = list => list.map(c => hosts[c.cli].name).join(', ').replace(/, ([^,]*)$/, ' and $1');
  const open = clis.filter(c => c.state === 'out_of_date' || c.changes.length);
  const yours = clis.filter(c => c.state === 'needs_you');
  const done = setupStep === 'done';
  const running = setupStep === 'running';
  const title = done ? (yours.length ? 'Almost ready' : 'Swarmyard is ready')
    : fresh ? 'Set up Swarmyard'
    : open.length ? 'Swarmyard’s setup is out of date' : 'Swarmyard needs you';
  const close = action('close', closeSetup);
  close.setAttribute('aria-label', 'Close');
  close.append(icon('cross'));
  const header = el('header');
  const head = group('goal', el('span', 'mark'), group('copy', el('span', 'title', title)));
  header.append(head);
  if (!running) header.append(close);
  const body = group('setup');
  if (done) body.append(el('p', '', 'Close your open sessions and start them again. Then end a request with “just swarm it”.'));
  else if (fresh) body.append(el('p', '', names(clis) + (clis.length > 1 ? ' don’t' : ' doesn’t') + ' know Swarmyard yet, so swarms can’t start.'));
  else if (open.length) body.append(el('p', '', names(open) + (open.length > 1 ? ' need' : ' needs') + ' an update to work with this version.'));
  for (const cli of yours) if (cli.reason) body.append(el('p', '', hosts[cli.cli].name + ': ' + cli.reason));
  if (setupError) body.append(el('p', 'danger', setupError));
  const buttons = group('buttons');
  if (!done && open.length) {
    const go = action('primary', runSetup);
    go.disabled = running;
    if (running) go.append(el('span', 'ring'));
    go.append(running ? 'Setting up…' : setupStep === 'failed' ? 'Try again' : fresh ? 'Set up' : 'Update');
    buttons.append(go);
  }
  if (done) buttons.append(Object.assign(action('primary', closeSetup), { textContent: 'Got it' }));
  if (!running && (!done || yours.length)) {
    buttons.append(Object.assign(action('link', () => invoke('setup_open')), { textContent: open.length ? 'What changes?' : 'Open Swarmyard' }));
  }
  body.append(buttons);
  const section = el('section');
  section.append(header, body);
  return section;
}

function acceptOffer(next) {
  // The answer stays on the card until it is closed.
  if (offerStep === 'asked') offer = next;
  refresh();
}

async function adopt() {
  offerStep = 'running';
  offerError = '';
  refresh();
  try {
    await bridge.core.invoke('offer_accept', { id: offer.id });
    offerStep = 'done';
  } catch (error) {
    offerError = String(error);
    offerStep = 'asked';
  }
  refresh();
}

async function closeOffer(forGood) {
  if (offerStep !== 'done') await invoke('offer_close', { id: offer.id, forGood: forGood || isNews(offer) });
  offerStep = 'asked';
  offerError = '';
  // Another one may have come while this one was answered.
  offer = await bridge.core.invoke('offer_snapshot').catch(() => null);
  refresh();
}

// Nothing to answer: the model is in use already.
const isNews = offer => !offer.changes.length;

// What changes, a line for each place in the user's own lists.
function replaced(changes) {
  const olds = [...new Set(changes.map(change => change.old))];
  return olds.map(old => {
    const places = el('ul', 'places');
    for (const change of changes.filter(c => c.old === old)) {
      const row = el('li');
      const level = change.list === 'level';
      row.append(level ? strength(change.name) : icon('list'),
        el('span', 'place', level ? roles[change.name]
          : change.list === 'advisor' ? 'Advisor'
          : taskName(change.name) + (change.difficulty === 'default' ? '' : ', ' + label(change.difficulty).toLowerCase())),
        el('span', 'effort', (change.old_effort === change.new_effort ? ''
          : label(change.old_effort) + ' → ') + label(change.new_effort) + ' effort'));
      places.append(row);
    }
    return group('swap', el('p', '', 'Replaces ' + old + ' in'), places);
  });
}

function offerSection() {
  const done = offerStep === 'done';
  const running = offerStep === 'running';
  const news = isNews(offer);
  const header = el('header');
  header.append(group('goal', providerLogo(offer.provider), group('copy',
    el('span', 'title', done ? offer.name + ' is in use' : offer.known && !news ? 'Suggested switch: ' + offer.name : offer.company + ' released ' + offer.name.replace(/ (?=\d)/g, '\u00a0')))));
  if (!running) {
    const close = action('close', () => closeOffer(false));
    close.setAttribute('aria-label', done || news ? 'Close' : 'Ask me later');
    close.append(icon('cross'));
    header.append(close);
  }
  const body = group('setup');
  body.append(el('p', '', done ? 'New work uses it from now on. Undo is in Config.' : offer.why));
  if (!done) body.append(...replaced(offer.changes));
  if (offerError) body.append(el('p', 'danger', offerError));
  const buttons = group('buttons');
  if (done || news) buttons.append(Object.assign(action('primary', () => closeOffer(false)), { textContent: 'Got it' }));
  else {
    const yes = Object.assign(action('primary', adopt), { textContent: running ? 'Switching…' : 'Switch' });
    const no = Object.assign(action('link', () => closeOffer(true)), { textContent: 'No, keep mine' });
    yes.disabled = no.disabled = running;
    buttons.append(yes, no);
  }
  body.append(buttons);
  const section = el('section');
  section.append(header, body);
  return section;
}

function acceptModes(next) {
  modes = next?.modes;
  if (modes) syncClock(modes.now);
  if (next?.notices[0]?.id !== notices[0]?.id) noticeError = '';
  notices = next?.notices || [];
  refresh();
}

const modeName = id => modes?.all.find(mode => mode.id === id)?.name || label(id);

async function answer(id, yes) {
  try {
    await bridge.core.invoke('notice_answer', { id, yes });
    noticeError = '';
  } catch (error) {
    noticeError = yes ? String(error) : '';
  }
  // A no closes it in any case; a yes that failed stays, to try again.
  if (!noticeError) {
    notices = notices.filter(notice => notice.id !== id);
    noticeEnds.delete(id);
  }
  refresh();
}

const strong = (text, tone) => el('b', tone, text);

// The sign, the title, the words, and the answers: yes, no. Without a yes it
// goes by itself.
function noticeWords(notice) {
  const { wish, gap, hours_left: hours } = notice;
  const room = ['There is room again: ', strong(finite(hours) && hours <= 336 ? inHours(hours * 3600000) + ' left' : 'more than 2 weeks', 'fine'), ' at this rate.'];
  const from = Date.parse(gap?.from);
  const runsOut = verb => ['At this rate all your AI ' + verb + ' ', strong(when(from)), ', ',
    strong(inHours(Date.parse(gap?.until) - from) + ' before the first reset.', 'warm')];
  const save = wish?.why === 'save';
  const to = modeName(wish?.to || notice.to);
  if (notice.kind === 'suggest') {
    if (save) return [[icon('wait'), 'warm'], 'Switch to ' + to + ' for now?', runsOut('runs out'), 'Switch to ' + to, 'Not now'];
    if (wish.why === 'room') return [[icon('home')], 'Back to ' + to + '?', room, 'Switch back', 'Stay on ' + modeName(notice.from)];
    return [[icon('up')], 'Your plans have room for ' + to, ['It uses stronger models and bigger swarms than your own setting.'], 'Switch to ' + to, 'Keep mine'];
  }
  if (notice.kind === 'switched') return [[icon('swap')], 'Switched to ' + to, save ? runsOut('would run out') : room, 'Undo', 'OK'];
  if (notice.kind === 'burn_ended') return [[flame(), 'over', 'check'], 'Burn has ended', ['Back to ', strong(to + '.')]];
  const { name, stand } = notice;
  const limit = Date.parse(notice.limit_at);
  const reset = Date.parse(notice.resets_at);
  const resets = reset > now ? [' Resets in ', strong(inHours(reset - now) + '.')] : [];
  const logo = (tone, symbol) => [providerLogo(notice.provider), tone, symbol];
  if (stand === 'lasts') return [logo('fine', 'check'), name + ' lasts again', reset > now
    ? ['It should last until the reset in ', strong(inHours(reset - now) + '.', 'fine')] : ['It should last until the reset.']];
  if (stand === 'at_limit') return [logo('hot', 'cross'), name + ' is at its limit', ['Nothing is left for now.', ...resets]];
  return [logo('warm', 'wait'), name + ' is likely to run out', [...limit > now
    ? ['Limit likely ', strong(when(limit) + ', in ' + inHours(limit - now) + '.', 'warm')] : ['It is used faster than it lasts.'], ...resets]];
}

function noticeSection(notice) {
  const [[mark, tone = 'fine', badge], title, words, yes, no] = noticeWords(notice);
  const close = action('close', () => answer(notice.id, false));
  close.setAttribute('aria-label', 'Close');
  close.append(icon('cross'));
  const sign = group('sign ' + tone, mark);
  if (badge) sign.append(group('badge', icon(badge)));
  const header = el('header');
  header.append(group('goal', sign, group('copy', el('span', 'title', title))), close);
  const text = el('p');
  text.append(...words);
  const body = group('setup', text);
  if (noticeError) body.append(el('p', 'danger', noticeError));
  if (yes) {
    const on = (classes, text, value) => Object.assign(action(classes, () => answer(notice.id, value)), { textContent: text });
    if (notice.kind === 'switched') {
      const undo = on('link undo', yes, true);
      undo.prepend(icon('undo'));
      body.append(group('buttons', on('primary', no, false), undo));
    } else body.append(group('buttons', on('primary', yes, true), on('link', no, false)));
  }
  const section = el('section', 'notice');
  section.append(header, body);
  return section;
}

async function changeBurn(command) {
  try {
    await bridge.core.invoke(command);
    noticeError = '';
  } catch (error) {
    noticeError = String(error);
  }
  refresh();
}

function burnSection(left) {
  const title = el('span', 'title', 'Burn · ');
  title.append(el('span', 'burn-time', inHours(left) + ' left'));
  const header = el('header');
  header.append(group('goal', group('sign', flame()), group('copy', title)));
  const body = group('setup', el('p', '', burnText));
  if (noticeError && !notices.length) body.append(el('p', 'danger', noticeError));
  const button = (classes, text, command) => Object.assign(action(classes, () => changeBurn(command)), { textContent: text });
  body.append(group('buttons', button('burn-button', '+1 hour', 'extend_burn'), button('link', 'Turn off', 'end_mode')));
  const section = el('section', 'notice');
  section.append(header, body);
  return section;
}

// Each outcome has its own lifetime. Retain dismissed IDs while the host
// keeps sending them, even after the last group has hidden the window.
function refresh() {
  clearTimeout(deadline);
  const time = Date.now();
  const visible = [];
  let until = Infinity;
  for (const entry of entries.values()) {
    if (!hovering && entry.expires && entry.expires <= time) entry.closed = true;
    if (entry.closed) continue;
    visible.push(entry);
    if (entry.expires) until = Math.min(until, entry.expires);
  }
  tick();
  const burn = burnLeft(modes);
  const notice = setup ? null : notices[0];
  // What asks nothing goes after a while, but not from under the pointer.
  if (notice && ['provider', 'burn_ended'].includes(notice.kind)) {
    if (!noticeEnds.has(notice.id)) noticeEnds.set(notice.id, time + noticeTime);
    const end = noticeEnds.get(notice.id);
    if (end > time) until = Math.min(until, end);
    else if (!hovering) return answer(notice.id, false);
  }
  const expanded = (visible.length || burn) && (hovering || time < expandedUntil);
  if (!hovering && expandedUntil > time) until = Math.min(until, expandedUntil);
  if (!hovering && finite(until)) deadline = setTimeout(refresh, until - time);
  if (!visible.length && !burn && !notice) {
    hovering = false;
    expandedUntil = 0;
  }
  // What asks stays until it is answered; folded work is one line below it.
  const asks = setup ? setupSection() : notice ? noticeSection(notice) : offer ? offerSection() : null;
  const burns = burn ? [burnSection(burn)] : [];
  present(asks ? sheet(visible, !expanded, asks, ...burns)
    : !visible.length && !burn ? null : expanded ? sheet(visible, false, ...burns) : pill(visible, burn));
}

function expand() {
  clearTimeout(hoverTimer);
  expandedUntil = Date.now() + dwell;
  refresh();
}

const pointed = () => bridge.core.invoke('live_pointed').catch(() => false);

// After each resize the web view says again that the pointer is here, where it
// last saw it. Only the system knows, or the card would open and close forever.
let asking = false;
async function arrive() {
  if (hovering || asking) return;
  asking = true;
  const here = await pointed();
  asking = false;
  if (!here) return;
  hovering = true;
  if (setup || offer || notices.length || content.querySelector('.pill')) hoverTimer = setTimeout(expand, 180);
}
content.addEventListener('pointerenter', arrive);
// The pointer can really come after a false report, without entering again.
content.addEventListener('pointermove', arrive);
function leave() {
  clearTimeout(hoverTimer);
  if (!hovering) return;
  hovering = false;
  expandedUntil = Date.now() + grace;
  refresh();
}
content.addEventListener('pointerleave', () => { if (!moving) leave(); });

// A window without focus is not always told that the pointer left it.
async function checkPointer() {
  if (hovering && !moving && !await pointed()) leave();
}

function action(classes, click) {
  const node = el('button', classes);
  node.tabIndex = -1;
  node.addEventListener('click', click);
  return node;
}

function count(agents, state) {
  return agents.filter(agent => agent.state === state).length;
}

function activity(items) {
  const running = items.reduce((sum, item) => sum + count(item.agents, 'running'), 0);
  if (items.every(item => item.state === 'paused')) return swarmStates.paused[2];
  if (running) return running + ' running';
  const { checking } = items.find(item => item.checking) || {};
  if (checking) return 'Testing, ' + checking.number + ' of ' + checking.total;
  if (items.some(item => item.waiting && item.agents.length)) return stepStates.waiting[2];
  const planned = items.length === 1 && !items[0].agents.length && items[0].planned;
  if (planned) return planned + ' planned';
  return items.some(item => item.agents.length) ? 'Finishing…' : 'Starting…';
}

// How many of those at work are of each level, strongest first.
function levelCounts(items) {
  const levels = items.flatMap(item => item.agents).filter(a => a.state === 'running').map(a => a.level);
  const known = tiers.filter(tier => levels.includes(tier)).reverse();
  if (!known.length) return [];
  const counts = el('span', 'counts');
  for (const tier of known) {
    const number = levels.filter(level => level === tier).length;
    const part = el('span', 'count');
    part.title = number + ' ' + roles[tier];
    part.append(strength(tier), String(number));
    counts.append(part);
  }
  return [counts];
}

function pill(entries, burn) {
  const items = entries.map(e => e.item);
  const button = action('face pill', expand);
  if (burn) {
    button.append(flame(), el('span', 'burn-time', (items.length ? '' : 'Burn · ') + inHours(burn)));
    if (!items.length) {
      button.append(icon('down'));
      return button;
    }
    button.append(el('span', 'divider'));
  }
  const paused = items.every(item => item.state === 'paused');
  if (!items.some(isOpen)) {
    button.append(summary(items), icon('down'));
    return button;
  }
  button.append(paused ? icon('pause') : el('span', 'ring'), activity(items), ...levelCounts(items), icon('down'));
  return button;
}

// One line for all tasks of a project.
function summary(items) {
  const agents = items.flatMap(item => item.agents);
  const state = ['running', 'paused', 'failed', 'stopped', 'done'].find(s => items.some(item => item.state === s));
  if (state === 'running') return el('span', 'status good', activity(items));
  if (state === 'paused' || state === 'stopped') return status(swarmStates[state]);
  const done = count(agents, 'done');
  const failed = count(agents, 'failed');
  if (state === 'failed' && !failed) return status(swarmStates.failed);
  const text = [done && done + ' done', failed && failed + ' failed'].filter(Boolean).join(', ');
  return status(failed ? swarmStates.failed : swarmStates.done, text && el('span', '', text));
}

function agentRow(item, agent, open) {
  const row = action('agent', open);
  const { provider, model, effort, state, level } = agent;
  const [symbol, tone, name] = stepStates[state];
  const badge = el('span', 'badge ' + state + ' ' + tone);
  badge.title = name;
  badge.append(state === 'running' ? el('span', 'ring') : icon(state === 'failed' ? 'you' : symbol));
  const logo = providers.includes(provider) ? providerLogo(provider) : el('span', 'mark');
  const task = agent.title?.trim() || 'Agent';
  const called = model || label(provider);
  const hard = effort ? label(effort) + ' effort' : '';
  const using = el('span', 'model');
  using.append(el('strong', '', called), hard && ' · ' + hard);
  using.title = [called, hard].filter(Boolean).join(', ');
  const start = Date.parse(agent.started_at);
  const end = Date.parse(agent.finished_at || item.finished_at);
  const elapsed = timed(() => {
    if (!finite(start) || (!finite(end) && state !== 'running')) return name;
    return span(Math.max(0, (finite(end) ? end : now) - start));
  });
  elapsed.dataset.period = [start, end].join('/');
  const role = roles[level] ? [el('span', 'role', roles[level])] : [];
  role[0]?.prepend(strength(level));
  row.dataset.key = JSON.stringify([item.kind, item.id, agent.id]);
  row.title = task;
  row.setAttribute('aria-label', [task, label(provider), called, hard, roles[level], name].filter(Boolean).join(', '));
  row.append(group('provider', logo, badge),
    group('copy', el('span', 'task', task), using), group('facts', elapsed, ...role));
  return row;
}

function taskFor({ key, item }, limit, named) {
  const { id, kind, agents } = item;
  const open = () => invoke('live_open', { id, kind });
  const task = group('work');
  task.dataset.key = key;
  if (named && item.name) {
    const name = action('name', open);
    name.title = item.name;
    name.append(el('span', '', item.name));
    task.append(name);
  }
  const priority = { failed: 0, running: 1, done: 2 };
  const shown = agents.length <= limit ? agents :
    [...agents].sort((a, b) => priority[a.state] - priority[b.state]).slice(0, limit);
  for (const agent of shown) task.append(agentRow(item, agent, open));
  if (agents.length > limit) {
    const more = action('more', open);
    more.textContent = '+' + (agents.length - limit) + ' more';
    task.append(more);
  }
  return task;
}

function sectionFor(tasks, folded) {
  const items = tasks.map(({ entry }) => entry.item);
  const { id, kind, project, project_name: folder } = items[0];
  const goal = action('goal', () => invoke('live_open', { id, kind }));
  goal.title = folder || label(kind);
  // The only task stands with its project; several each get a heading.
  const [only, ...others] = items.map(item => item.name);
  const names = group('copy', el('span', 'title', goal.title));
  if (only && !others.length) names.append(el('span', 'task-name', only));
  goal.append(el('span', 'mark'), names, summary(items));
  const close = action('close', () => {
    for (const { entry } of tasks) {
      const current = entries.get(entry.key);
      if (current) current.closed = true;
    }
    refresh();
  });
  close.setAttribute('aria-label', 'Close ' + goal.title);
  close.append(icon('cross'));
  const header = el('header');
  header.dataset.key = project;
  header.append(goal, close);
  const section = el('section');
  section.append(header);
  const work = tasks.map(({ entry, limit }) => taskFor(entry, limit, others.length)).filter(task => task.childElementCount);
  if (work.length && !folded) section.append(group('tasks', ...work));
  return section;
}

function sheet(entries, folded, ...before) {
  // Share the six places round-robin so a large group can't hide a small one.
  const limits = entries.map(() => 0);
  let left = 6;
  for (let round = 0; round < 6 && left; round++) {
    entries.forEach(({ item }, i) => {
      if (left && item.agents.length > round) {
        limits[i]++;
        left--;
      }
    });
  }
  const projects = new Map();
  entries.forEach((entry, i) => {
    const { project } = entry.item;
    if (!projects.has(project)) projects.set(project, []);
    projects.get(project).push({ entry, limit: limits[i] });
  });
  return group('face sheet', ...before, ...[...projects.values()].map(tasks => sectionFor(tasks, folded)),
    ...(folded || !entries.length ? [] : [turnOff()]));
}

// Two clicks, because only the settings bring the card back.
let turningOff = false;
function turnOff() {
  const line = group('foot');
  const set = on => { turningOff = on; refresh(); };
  if (turningOff) {
    line.append(el('span', '', 'You can turn it on again in Settings.'),
      Object.assign(action('link', () => set(false)), { textContent: 'Keep' }),
      Object.assign(action('link', () => { set(false); invoke('live_off'); }), { textContent: 'Turn off' }));
  } else {
    line.append(el('span', '', 'Drag to move'),
      Object.assign(action('link', () => set(true)), { textContent: 'Turn off card' }));
  }
  return line;
}

// The host moves the window until the button is let go. Meanwhile the card
// neither changes nor takes the release for a click.
let moving = null;
let pressed = null;
let moved = false;
content.addEventListener('pointerdown', event => {
  moved = false;
  pressed = event.button === 0 ? [event.screenX, event.screenY] : null;
});
content.addEventListener('pointermove', event => {
  if (!pressed || !(event.buttons & 1)) return;
  if (Math.hypot(event.screenX - pressed[0], event.screenY - pressed[1]) < 4) return;
  pressed = null;
  moved = true;
  clearTimeout(hoverTimer);
  document.body.classList.add('moving');
  moving = invoke('live_drag').then(() => {
    moving = null;
    document.body.classList.remove('moving');
  });
});
content.addEventListener('pointerup', () => { pressed = null; });
content.addEventListener('click', event => {
  if (!moved) return;
  moved = false;
  event.preventDefault();
  event.stopPropagation();
}, true);

// One resize in flight at a time. While the window or card is moving,
// keep only the latest requested view. Never hide over a newer arrival.
let pending;
let drawing = false;
let hidden = false;
let size = { width: 0, height: 0 };

async function resize(width, height) {
  if (width === size.width && height === size.height) return;
  size = { width, height };
  await invoke('live_resize', size);
}

function motion(node, from, to, duration) {
  if (reduce.matches) return;
  const animation = node.animate([from, to], {
    duration, easing: 'cubic-bezier(.2,.7,.25,1)', fill: to.opacity === 0 ? 'forwards' : 'none',
  });
  return animation.finished.catch(() => {});
}

async function change(face) {
  const old = content.firstElementChild;
  if (!face) {
    if (old) {
      old.classList.add('leaving');
      await motion(old, { opacity: 1 }, { opacity: 0, transform: 'translate(8px,-5px)' }, 180);
      old.remove();
    }
    if (!hidden && pending === undefined) {
      hidden = true;
      await invoke('live_hide');
    }
    return;
  }
  hidden = false;
  if (old?.lastElementChild.isEqualNode(face)) return resize(old.offsetWidth, old.offsetHeight);
  const oldHeight = old?.firstElementChild.offsetHeight;

  const back = group('panel');
  const next = group('frame measuring', back, face);
  document.body.append(next);
  const width = next.offsetWidth;
  const height = next.offsetHeight;
  const newHeight = back.offsetHeight;
  await resize(Math.max(width, size.width), Math.max(height, size.height));
  if (pending !== undefined) {
    next.remove();
    return;
  }

  const animations = [];
  const previous = old?.lastElementChild;
  const changedMode = previous && previous.className !== face.className;
  const positions = new Map();
  if (previous && !changedMode && !reduce.matches) {
    for (const node of previous.querySelectorAll('[data-key]')) {
      positions.set(node.dataset.key, node.getBoundingClientRect().top);
    }
  }
  if (changedMode) {
    old.classList.add('leaving');
    old.setAttribute('aria-hidden', 'true');
    document.body.append(old);
  }
  content.replaceChildren(next);
  next.classList.remove('measuring');
  if (!old) {
    animations.push(motion(next, { opacity: 0, transform: 'translate(12px,-9px)' }, { opacity: 1 }, 260));
  } else if (changedMode) {
    animations.push(motion(old, { opacity: 1 }, { opacity: 0, transform: 'scale(.78)' }, 180),
      motion(next, { opacity: 0, transform: 'scale(.92)' }, { opacity: 1 }, 230));
  } else if (newHeight !== oldHeight) {
    // Stretch only the background. Type and icons stay at their native size.
    animations.push(motion(back, { transform: 'scaleY(' + oldHeight / newHeight + ')' },
      { transform: 'none' }, 210));
  }
  if (previous && !changedMode && !reduce.matches) {
    for (const node of face.querySelectorAll('[data-key]')) {
      const top = positions.get(node.dataset.key);
      if (top === undefined) {
        animations.push(motion(node, { opacity: 0, transform: 'translateY(-5px)' }, { opacity: 1 }, 240));
      } else {
        const dy = top - node.getBoundingClientRect().top;
        if (dy) animations.push(motion(node, { transform: 'translateY(' + dy + 'px)' }, { transform: 'none' }, 210));
      }
    }
  }
  await Promise.all(animations);
  old?.remove();
  if (pending === undefined) await resize(width, height);
}

async function present(face) {
  pending = face;
  if (drawing) return;
  drawing = true;
  try {
    while (pending !== undefined) {
      const current = pending;
      pending = undefined;
      await moving;
      await change(current);
    }
  } finally {
    drawing = false;
  }
}

// The time left is told in minutes, so it is drawn again only when one is over.
let burnShown = '';
function followBurn() {
  if (modes?.active?.mode !== 'burn') return;
  tick();
  const text = burnLeft(modes) ? inHours(burnLeft(modes)) : '';
  if (text !== burnShown) refresh();
  burnShown = text;
}

async function start() {
  if (!bridge) return;
  setInterval(() => {
    checkPointer().catch(console.error);
    followBurn();
    if (document.hidden || !content.querySelector('.timed')) return;
    tick();
    updateTimes();
  }, 1000);
  await bridge.event.listen('live', event => accept(event.payload));
  let told = false;
  await bridge.event.listen('setup', event => {
    told = true;
    acceptSetup(event.payload);
  });
  let asked = false;
  await bridge.event.listen('offer', event => {
    asked = true;
    acceptOffer(event.payload);
  });
  let paced = false;
  await bridge.event.listen('modes', event => {
    paced = true;
    acceptModes(event.payload);
  });
  // All are known before anything is drawn: with nothing to show the page hides
  // the window, and only a new event would bring it back.
  const [initial, card, model, pace] = await Promise.all(
    ['live_snapshot', 'setup_snapshot', 'offer_snapshot', 'modes_snapshot'].map(c => bridge.core.invoke(c)));
  if (!told) setup = card;
  if (!asked) offer = model;
  if (!paced && pace) ({ modes, notices } = pace);
  if (!received) accept(initial);
  else refresh();
}

start().catch(console.error);
