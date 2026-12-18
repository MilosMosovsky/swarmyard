'use strict';

// The Swarm tab. popup.js draws it through renderSwarm() and lends it the
// shared parts. This file loads before popup.js.

// What each coding agent is called, and the provider whose icon it has.
const hosts = {
  claude: { name: 'Claude Code', provider: 'claude' },
  codex: { name: 'Codex', provider: 'codex' },
  agy: { name: 'Antigravity', provider: 'antigravity' },
};
const shares = [5, 10, 20, 30];
// icon, colour and words. The icon and the words each tell the state alone.
const setupStates = {
  ready: ['check', 'good', 'Ready'],
  out_of_date: ['update', 'attention', 'Update needed'],
  needs_you: ['you', 'attention', 'Needs you'],
};

// What is open on this tab: `id` of a swarm's page, `cli` of a row, `setup` when
// the ready list is unfolded, `confirming` a swarm's id or 'remove'.
let place = {};
let restart = []; // the agents just set up, until the user has read the note
const busy = new Map(); // commands under way: what they change -> what they do
const stopping = new Set(); // told to stop, and still winding down

// --- Small parts

function sentence(text) {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

function folder(path) {
  const node = el('span', 'folder', path.split('/').filter(Boolean).at(-1) || path);
  node.title = path;
  return node;
}

function canResume(swarm) {
  return swarm.state === 'paused' || swarm.state === 'stopped';
}

function hasResult(swarm) {
  return !isOpen(swarm) && (swarm.state === 'done' || !!swarm.result_path);
}

function isNew(swarm) {
  return swarm.state === 'done' && !swarm.opened;
}

// --- Commands

// Sends one command. Until it ends, `key` can't send another, and its button
// says so but keeps the focus.
async function send(key, doing, command, args, done) {
  if (busy.has(key)) return render(); // a menu may show a choice that was not sent
  busy.set(key, doing);
  const from = document.activeElement?.dataset.key;
  const tab = view;
  if (messageView === tab) feedback('');
  render();
  try {
    await bridge.core.invoke(command, args);
    done?.();
    await readLatest();
  } catch (error) {
    feedback(String(error), true, tab);
  }
  busy.delete(key);
  shownSwarm = null;
  if (view !== tab || saving || pressed || fieldActive()) return; // catchUp() follows
  // Snapshots on the way may have moved the focus. Only now is it clear what
  // took the place of the pressed control, unless the user went elsewhere.
  const here = document.activeElement;
  const waiting = here === document.body || here === main || [from, ...heirs(from || '')].includes(here.dataset.key);
  render(from && waiting ? from : here.dataset.key);
}

function commandButton(key, classes, text, waiting, click) {
  const b = button(key, classes, waiting || text, () => {
    if (!waiting) click();
  });
  if (waiting) b.setAttribute('aria-disabled', 'true');
  return b;
}

function working(data) {
  return data.syncing || busy.has('setup');
}

function sync(clis, cli = null) {
  send('setup', 'sync', 'sync_clis', { cli }, () => { restart.push(...clis.map(c => c.cli)); });
}

function control(swarm, action) {
  const doing = { stop: 'Stopping…', pause: 'Pausing…', resume: 'Resuming…' }[action];
  send(swarm.id, doing, 'control_swarm', { id: swarm.id, action },
    () => { if (action === 'stop') stopping.add(swarm.id); });
}

function ask(what, focus) {
  place.confirming = what;
  render(focus);
  content.querySelector('.removal')?.scrollIntoView({ block: 'nearest' });
}

// --- Set up

function names(clis, last) {
  return list(clis.map(c => hosts[c.cli]?.name || c.cli), last);
}

function together(clis) {
  return clis.length === Object.keys(hosts).length ? 'all three' : names(clis);
}

function setupRow(data, cli, states, settable, verb) {
  const { name, provider } = hosts[cli.cli] || { name: cli.cli };
  const opened = place.cli === cli.cli;
  const key = 'cli-' + cli.cli;
  const row = button(key, 'line setup-row', '', () => {
    place.cli = opened ? null : cli.cli;
    render(key);
    content.querySelector('.mover')?.scrollIntoView({ block: 'nearest' });
  });
  row.setAttribute('aria-expanded', String(opened));
  if (provider) row.append(providerLogo(provider));
  row.append(el('span', 'identity', name), status(states[cli.state] || ['you', 'quiet', cli.state]),
    icon(opened ? 'up' : 'down'));
  if (!opened) {
    if (cli.state === 'needs_you' && cli.reason) row.append(el('span', 'excerpt', sentence(cli.reason)));
    return row;
  }

  const panel = group('mover');
  const { changes = [], notes = [] } = cli;
  if (cli.state === 'ready') panel.append(el('p', '', 'Everything is in place.'));
  else if (cli.reason && (cli.state !== 'out_of_date' || !changes.length)) panel.append(el('p', 'said', cli.reason));
  if (changes.length) panel.append(el('h4', '', 'What will change'), bullets(changes));
  if (notes.length) panel.append(el('h4', '', 'Good to know'), bullets(notes));
  const stuck = cli.state === 'needs_you' && !changes.length;
  if (stuck || (changes.length && settable.length > 1)) {
    panel.append(commandButton('sync-' + cli.cli, 'target', stuck ? 'Try again' : verb + ' only ' + name,
      working(data) && 'One moment…', () => sync([cli], cli.cli)));
  }
  return group('', row, panel);
}

function bullets(texts) {
  const box = el('ul', 'said');
  box.append(...texts.map(text => el('li', '', text)));
  return box;
}

function renderSetup(data, fresh) {
  const settable = data.clis.filter(c => c.state === 'out_of_date' || (c.state === 'needs_you' && c.changes?.length));
  // Nothing was ever set up as far as we can tell, so there is nothing to update.
  const states = fresh ? { ...setupStates, out_of_date: ['update', 'attention', 'Not set up'] } : setupStates;
  content.append(section(fresh ? 'Set up Swarmyard' : 'Set up', ''));
  if (fresh) {
    content.append(hint('Connect the coding agents on this Mac. They then share the work: each job goes to a model with room left, and a swarm puts several on one request.'));
  }
  const verb = fresh ? 'Set up' : 'Update';
  content.append(group('list', ...data.clis.map(cli => setupRow(data, cli, states, settable, verb))));
  if (settable.length) {
    const waiting = working(data) && (busy.get('setup') === 'remove' ? 'Removing…' : 'Setting up…');
    const all = commandButton('sync', 'primary wide', verb + ' ' + together(settable), waiting, () => sync(settable));
    if (waiting) all.prepend(icon('wait'));
    content.append(all, hint(waiting ? 'This can take up to 30 seconds.'
      : (fresh ? 'Swarmyard adds itself to their settings and keeps a backup. ' : '') + 'Click a row to see what changes.'));
  }
}

function renderReady(data, ready) {
  const opened = !!place.setup;
  const head = button('setup', 'line setup-row', '', () => {
    place.setup = !opened;
    place.cli = null;
    render('setup');
    if (place.setup) content.querySelector('.removal')?.scrollIntoView({ block: 'nearest' });
  });
  head.setAttribute('aria-expanded', String(opened));
  head.append(el('span', 'identity', 'Set up'), status(['check', 'good', label(together(ready)) + ' ready']),
    icon(opened ? 'up' : 'down'));
  const noted = data.clis.filter(c => c.notes?.length);
  if (noted.length && !opened) head.append(el('span', 'excerpt', 'Something to check in ' + names(noted)));
  const box = group('list settings', head);
  if (opened) box.append(...data.clis.map(cli => setupRow(data, cli, setupStates, [])));
  content.append(box);
}

function renderRestart(data) {
  const done = data.clis.filter(c => restart.includes(c.cli) && c.state === 'ready');
  if (!done.length || working(data)) return;
  const note = group('advice restart', el('strong', '', label(together(done)) + (done.length > 1 ? ' are ready' : ' is ready')),
    el('p', '', 'Open sessions need a restart: close them and start them again.'),
    ...(data.swarms.length ? [] : tryIt(data, done)),
    button('restarted', 'link', 'Got it', () => {
      restart = [];
      render('setup');
    }));
  note.setAttribute('role', 'status');
  content.append(note);
}

function renderRemoveAll(data) {
  const there = data.clis;
  const row = group('removal');
  if (place.confirming === 'remove') {
    row.append(el('h3', '', 'Remove Swarmyard from ' + together(there) + '?'),
      hint('This takes out its instructions, tools and keywords. ' +
        'Your own settings, your swarms and their results stay.'),
      group('row', button('cancel-remove', 'link', 'Cancel', () => ask(null, 'remove-all')),
        button('confirm-remove', 'destructive', 'Remove from all', () => {
          place.confirming = null;
          restart = [];
          send('setup', 'remove', 'remove_from_clis', {});
        })));
  } else {
    const removing = busy.get('setup') === 'remove' && 'Removing…';
    const remove = commandButton('remove-all', 'destructive', 'Remove from all', removing || (working(data) && 'Remove from all'),
      () => ask('remove', 'cancel-remove'));
    remove.prepend(icon('trash'));
    row.append(remove);
  }
  content.append(row);
}

// --- Swarms

function swarmStatus(swarm) {
  const started = Date.parse(swarm.started_at);
  const state = swarmStates[swarm.state] || ['you', 'quiet', swarm.state];
  return status(state, swarm.state === 'running' && finite(started) &&
    timed(() => 'Running for ' + span(Math.max(0, now - started))));
}

function swarmProviders(swarm) {
  const row = group('logos');
  for (const name of providers.filter(p => swarm.tasks?.some(t => t.provider === p))) {
    const logo = providerLogo(name);
    logo.alt = logo.title = label(name);
    row.append(logo);
  }
  return row;
}

// Why it doesn't run, and when it will.
function swarmReason(swarm) {
  const box = group('reason');
  if (swarm.why && !stopping.has(swarm.id)) box.append(el('p', 'said', sentence(swarm.why)));
  if (swarm.state === 'paused') {
    const time = Date.parse(swarm.resume_at);
    box.append(el('p', 'next', null));
    box.lastChild.append(finite(time)
      ? timed(() => time > now ? 'Continues ' + when(time) : 'Continues in a moment')
      : 'Waits until you press Resume');
  }
  return box.childNodes.length ? [box] : [];
}

function swarmCount(swarm) {
  return el('span', 'count', swarm.done + ' of ' + swarm.total + ' done');
}

// One line, also while it asks for the confirming click.
function swarmActions(swarm, left) {
  const { id } = swarm;
  const row = group('row actions');
  if (place.confirming === id && isOpen(swarm)) {
    row.append(el('span', 'count', 'Finished steps are kept.'),
      button('keep-' + id, 'link', 'Cancel', () => ask(null, 'stop-' + id)),
      button('confirm-' + id, 'destructive', 'Stop swarm', () => {
        place.confirming = null;
        control(swarm, 'stop');
      }));
    return row;
  }
  row.append(left);
  const doing = busy.get(id) || (stopping.has(id) && 'Stopping…');
  if (isOpen(swarm)) {
    const pausing = doing === 'Pausing…' || swarm.why === 'pausing';
    if (swarm.state === 'running' && doing !== 'Stopping…') {
      const pause = commandButton('pause-' + id, 'target', 'Pause', pausing && 'Pausing…', () => control(swarm, 'pause'));
      pause.title = 'Running agents finish, and nothing new starts';
      row.append(pause);
    }
    const stop = commandButton('stop-' + id, 'target', 'Stop', doing === 'Stopping…' && doing,
      () => ask(id, 'keep-' + id));
    stop.prepend(icon('stop'));
    if (doing !== 'Resuming…') row.append(stop);
  }
  if (canResume(swarm) && !stopping.has(id) && doing !== 'Stopping…') {
    const resume = commandButton('resume-' + id, 'target', 'Resume', doing, () => control(swarm, 'resume'));
    resume.prepend(icon('run'));
    row.append(resume);
  }
  if (hasResult(swarm)) row.append(resultButton(swarm, 'primary'));
  return row;
}

function resultButton(swarm, classes) {
  const open = commandButton('result-' + swarm.id, classes, 'Open result', busy.has(swarm.id) && 'Opening…', () =>
    send(swarm.id, 'Opening…', 'open_result', { id: swarm.id }));
  open.append(icon('edit'));
  return open;
}

function openSwarm(id) {
  place = { ...place, id, confirming: null, top: main.scrollTop, focus: document.activeElement?.dataset.key };
  if (!rejected) message = '';
  render('title', 0);
}

function closeSwarm() {
  place = { ...place, id: null, confirming: null };
  render(place.focus, place.top);
}

// The button reaches over the whole entry; the other buttons lie on top of it.
function opener(swarm, ...parts) {
  const open = button('swarm-' + swarm.id, 'open', '', () => openSwarm(swarm.id));
  open.append(...parts);
  return open;
}

function activeSwarm(swarm) {
  const head = group('row', swarmStatus(swarm), swarmProviders(swarm), icon('next'));
  const left = swarmCount(swarm);
  left.append(' · ', folder(swarm.project));
  return group('list', group('entry active', opener(swarm, head, el('span', 'goal', swarm.goal)),
    ...swarmReason(swarm), meter(100 * swarm.done / swarm.total), swarmActions(swarm, left)));
}

function pastSwarm(swarm) {
  const detail = group('detail', swarmStatus(swarm), '·', folder(swarm.project));
  const ended = Date.parse(swarm.finished_at || swarm.started_at);
  if (finite(ended)) detail.append('·', timed(() => ago(ended)));
  const goal = el('span', 'goal', swarm.goal);
  if (isNew(swarm)) goal.prepend(el('span', 'new', 'New'), ' ');
  const row = group('entry past' + (isNew(swarm) ? ' unread' : ''), group('summary', opener(swarm, goal), detail));
  if (swarm.state === 'failed' && swarm.why) row.firstChild.append(el('p', 'excerpt', sentence(swarm.why)));
  if (canResume(swarm)) {
    row.append(commandButton('resume-' + swarm.id, 'link', 'Resume', busy.get(swarm.id), () => control(swarm, 'resume')));
  } else if (hasResult(swarm)) row.append(resultButton(swarm, 'link'));
  return row;
}

function renderSwarms(data, ready) {
  const active = data.swarms.filter(isOpen);
  const past = data.swarms.filter(s => !isOpen(s)).slice(0, 5);
  content.append(section('Swarms', ''), ...active.map(activeSwarm));
  if (past.length) {
    if (active.length) content.append(el('h4', '', 'Earlier'));
    content.append(group('list', ...past.map(pastSwarm)));
  } else if (!active.length) {
    const word = exampleWord(data);
    if (word) {
      content.append(hint('None yet.'), ...tryIt(data, ready));
    } else content.append(hint(data.keywords ? 'None yet. Turn on a strong keyword to ask for one.' : 'None yet.'));
  }
}

// --- One swarm

function stepEntry(task, title) {
  const state = stepStates[task.state] || ['you', 'quiet', task.state];
  const detail = group('detail', el('span', 'word', state[2]));
  if (task.model) {
    detail.append('·');
    if (providers.includes(task.provider)) detail.append(providerLogo(task.provider));
    detail.append(words(task.model));
  }
  if (task.round > 1) detail.append('· Round ' + task.round);
  const text = el('div', 'identity', title);
  text.append(detail);
  if (task.why) text.append(el('p', 'said', task.why));
  const row = group('step ' + state[1], icon(state[0]), text);
  row.setAttribute('role', 'listitem');
  return row;
}

function renderSteps(tasks) {
  const steps = new Map();
  for (const task of tasks) steps.set(task.step, [...steps.get(task.step) || [], task]);
  const box = group('list steps');
  box.setAttribute('role', 'list');
  box.setAttribute('aria-label', 'Steps');
  for (const [step, parts] of steps) {
    if (parts.length === 1 && !parts[0].item) {
      box.append(stepEntry(parts[0], words(step)));
      continue;
    }
    box.append(group('row step-name', el('h4', '', words(step)),
      el('span', 'count', parts.filter(t => t.state === 'done').length + ' of ' + parts.length + ' done')),
    ...parts.map(task => stepEntry(task, task.item || words(step))));
  }
  content.append(section('Steps', ''), box);
}

function fact(name, value) {
  const row = group('row fact', el('span', 'muted', name), value);
  content.append(row);
}

function renderOne(swarm) {
  const previous = button('back', 'link', 'Back', closeSwarm);
  previous.prepend(icon('back'));
  const title = el('h2', '', 'Swarm ' + place.id);
  title.dataset.key = 'title';
  title.tabIndex = -1;
  content.append(group('row subhead', previous, title));
  if (!swarm) {
    content.append(el('p', 'empty', 'This swarm is no longer in the list.'));
    return;
  }
  content.append(group('row', swarmStatus(swarm), swarmProviders(swarm)), el('p', 'goal whole', swarm.goal),
    ...swarmReason(swarm));
  if (isOpen(swarm)) content.append(meter(100 * swarm.done / swarm.total));
  content.append(swarmActions(swarm, swarmCount(swarm)));
  fact('Project', folder(swarm.project));
  const started = Date.parse(swarm.started_at);
  const finished = Date.parse(swarm.finished_at);
  if (finite(started)) fact('Started', timed(() => when(started)));
  if (finite(started) && finite(finished)) fact(swarm.state === 'done' ? 'Finished' : 'Ended', timed(() =>
    when(finished) + ', after ' + span(finished - started)));
  if (swarm.branch) {
    fact('Code is on branch', el('span', 'branch', swarm.branch));
    content.append(hint('Only on this Mac. Nothing was merged or pushed.'));
  }
  if (swarm.tasks?.length) renderSteps(swarm.tasks);
}

// --- Keywords

function exampleWord(data) {
  const builtIn = data.keywords?.built_in || [];
  const strong = builtIn.find(k => k?.on && k.strength === 'strong' &&
    !(k.word.toLowerCase() === 'ultracode' && data.ultracode === 'claude'));
  return strong?.word || data.keywords?.added?.find(Boolean);
}

// A first request to copy, for the agents that are ready.
function tryIt(data, ready) {
  const word = exampleWord(data);
  if (!word) return [];
  const ask = word === 'swarm' ? 'just swarm it' : word;
  return [hint('Then try this in ' + names(ready, 'or') + ':'), el('p', 'example', 'Review my login code, ' + ask)];
}

function showKeywords(open) {
  delete place.issue;
  if (open) place.top = main.scrollTop;
  place.keywords = open;
  render(open ? 'title' : 'keywords', open ? 0 : place.top);
}

function keywordLink(keywords) {
  const enabled = (keywords.built_in || []).filter(k => k?.on).length + (keywords.added?.length || 0);
  const row = button('keywords', 'line', '', () => showKeywords(true));
  row.append(el('span', 'identity', 'Keywords'), el('span', 'muted', enabled + ' on'), icon('next'));
  return row;
}

function setKeyword(word, on, options) {
  save([{ op: 'set_keyword', word, on }], options);
}

function renderKeywords(keywords) {
  const back = button('back', 'link', 'Back', () => showKeywords(false));
  back.prepend(icon('back'));
  const title = el('h2', '', 'Keywords');
  title.dataset.key = 'title';
  title.tabIndex = -1;
  content.append(group('row subhead', back, title));
  if (!keywords) return content.append(hint('Keywords are unavailable.'));
  const box = group('keywords');
  const added = keywords.added || [];
  const field = el('input');
  field.dataset.key = 'keyword';
  field.placeholder = 'Word or phrase';
  field.setAttribute('aria-label', 'New strong word or phrase');
  field.value = place.word || '';
  field.autocomplete = 'off';
  field.addEventListener('input', () => {
    place.word = field.value;
    clearIssue('keyword');
  });
  const add = () => {
    const word = field.value.trim();
    if (!word) return rejectHere('Enter a word or phrase.', 'keyword');
    setKeyword(word, true, { errorKey: 'keyword', focus: 'keyword', done: () => { place.word = ''; } });
  };
  field.addEventListener('keydown', event => {
    if (event.key === 'Enter' && !event.repeat && !event.isComposing) add();
  });
  box.append(el('h3', '', 'Strong words'), hint('Strong words always ask for a swarm.'),
    group('row add-word', field, button('add-word', 'primary', 'Add', add)));
  if (added.length) {
    const ours = group('list');
    for (const [i, word] of added.entries()) {
      const next = added[i + 1] || added[i - 1];
      const remove = rowAction('remove-word-' + word, 'remove', 'Remove ' + word, () =>
        setKeyword(word, false, { focus: next ? 'remove-word-' + next : 'keyword' }));
      ours.append(group('row line own-word', el('span', 'identity', word), remove));
    }
    box.append(el('h4', '', 'Your words'), ours);
  }
  for (const strength of ['strong', 'weak']) {
    const builtIn = (keywords.built_in || []).filter(k => k?.word && k.strength === strength);
    if (!builtIn.length) continue;
    if (strength === 'weak') box.append(el('h3', '', 'Weak words'), hint('The agent decides whether to start a swarm.'));
    else box.append(el('h4', '', 'Built in'));
    const rows = group('list');
    for (const { word, on } of builtIn) {
      const control = toggle('word-' + word, word, !!on, () => setKeyword(word, !on));
      control.className = 'line';
      control.prepend(el('span', 'identity', word));
      rows.append(control);
    }
    box.append(rows);
  }
  content.append(box);
}

// --- Settings

function swarmSetting(name, detail, value, menu) {
  const text = el('span', 'identity', name);
  text.append(el('span', 'detail', detail));
  return group('task-row', group('setting', text), picker(null, value, menu));
}

function renderSwarmSettings(data) {
  const share = data.weekly_share;
  const word = { swarmyard: 'Swarmyard', claude: 'Claude’s own' };
  const part = select('share', 'Most of a week one swarm may use',
    [...new Set([...shares, share])].filter(finite).sort((a, b) => a - b).map(n => [n, n + '%']), share, value =>
      save([{ op: 'set_swarm_weekly_share', weekly_share: Number(value) }],
        { text: 'One swarm may now use up to ' + value + '% of a week' }));
  const chosen = busy.get('ultracode') || data.ultracode;
  const ultracode = select('ultracode', '“Ultracode” in Claude Code starts', Object.entries(word), chosen, choice =>
    send('ultracode', choice, 'set_ultracode', { choice }));
  ultracode.disabled = working(data);
  const settings = group('list',
    swarmSetting('Limit per swarm', 'Part of each provider’s week', finite(share) ? 'Up to ' + share + '%' : 'Not set', part));
  if (data.keywords) settings.append(keywordLink(data.keywords));
  if (!data.keywords?.built_in?.some(k => k?.word?.toLowerCase() === 'ultracode' && !k.on)) {
    settings.append(swarmSetting('“Ultracode” starts', 'When you type it in Claude Code', word[chosen] || 'Not set', ultracode));
  }
  content.append(section('Settings', ''), settings);
}

// --- The tab

// The snapshot's part for this tab, without what is not installed or not there.
function swarmData(swarm) {
  const data = { ...swarm, clis: (swarm.clis || []).filter(c => c && c.state !== 'not_installed'), swarms: (swarm.swarms || []).filter(Boolean) };
  if (swarm.keywords) data.keywords = {
    built_in: (swarm.keywords.built_in || []).filter(k => k?.word),
    added: (swarm.keywords.added || []).filter(Boolean),
  };
  return data;
}

// Nothing was ever set up as far as we can tell.
function isFresh(data) {
  return !data.clis.some(c => c.state === 'ready') && !data.swarms.length;
}

// The app opens on Usage, so a new user sets it up there.
function renderWelcome() {
  if (!snapshot.swarm) return;
  const data = swarmData(snapshot.swarm);
  renderRestart(data);
  if (data.clis.length && isFresh(data)) renderSetup(data, true);
}

function renderSwarm() {
  const { swarm } = snapshot;
  if (!swarm) {
    content.append(el('p', 'empty', 'Swarms aren’t available yet.'));
    return;
  }
  const data = swarmData(swarm);
  for (const id of stopping) {
    if (!data.swarms.some(s => s.id === id && isOpen(s))) stopping.delete(id);
  }
  if (data.error) content.append(el('p', 'alert', data.error));
  if (place.keywords) return renderKeywords(data.keywords);
  if (place.id != null) {
    renderOne(data.swarms.find(s => s.id === place.id));
    return;
  }
  const ready = data.clis.filter(c => c.state === 'ready');
  const settled = !!ready.length && data.clis.every(c => c.state === 'ready');
  const fresh = isFresh(data);
  renderRestart(data);
  if (swarm.clis?.length && !data.clis.length) content.append(el('p', 'empty', 'Install Claude Code, Codex or Antigravity. It shows up here by itself.'));
  if (data.clis.length && !settled) renderSetup(data, fresh);
  if (data.swarms.length || ready.length) renderSwarms(data, ready);
  if (!fresh) renderSwarmSettings(data);
  else if (data.keywords) content.append(group('list settings', keywordLink(data.keywords)));
  if (settled) renderReady(data, ready);
  if (!fresh && data.clis.length && (!settled || place.setup)) renderRemoveAll(data);
}

// Where the keyboard goes when the control it was on is gone: to what took its
// place, such as Resume after Stop.
function heirs(key) {
  const [, what, name] = /^([^-]*)-?(.*)$/.exec(key);
  if (['stop', 'pause', 'resume', 'keep', 'confirm', 'result', 'swarm'].includes(what) && name !== 'remove') {
    return ['stop-', 'resume-', 'result-', 'swarm-'].map(start => start + name);
  }
  return place.keywords ? ['keyword', 'back'] : ['restarted', 'sync', 'setup'];
}

function closeRow() {
  const { cli } = place;
  if (!cli) return false;
  place.cli = null;
  render('cli-' + cli);
  return true;
}

// Escape closes the innermost open thing. False when there is none left.
function swarmEscape() {
  const { confirming, id, setup } = place;
  if (place.keywords) showKeywords(false);
  else if (confirming != null) ask(null, confirming === 'remove' ? 'remove-all' : 'stop-' + confirming);
  else if (id != null) closeSwarm();
  else if (closeRow()) return true;
  else if (setup) {
    place.setup = false;
    render('setup');
  } else return false;
  return true;
}
