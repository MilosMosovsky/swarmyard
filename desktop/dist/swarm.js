'use strict';

// The Swarm tab. popup.js draws it through renderSwarm() and lends it the
// shared parts. This file loads before popup.js.

const trayRuns = runDisclosures();
// icon, colour and words. The icon and the words each tell the state alone.
const setupStates = {
  ready: ['check', 'good', 'Ready'],
  out_of_date: ['update', 'attention', 'Update needed'],
  needs_you: ['you', 'attention', 'Needs you'],
};

let place = { page: 'overview' };
let restart = []; // the agents just set up, until the user has read the note
let syncNotes = [];
let retrySetup;
const busy = new Map(); // commands under way: what they change -> what they do
const stopping = new Set(); // told to stop, and still winding down

// --- Small parts

function sentence(text) {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

function folder(path) {
  const node = el('span', 'run-folder', path.split('/').filter(Boolean).at(-1) || path);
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
    const result = await bridge.core.invoke(command, args);
    done?.(result);
    await readLatest();
  } catch (error) {
    if (command === 'sync_clis') {
      retrySetup = args.cli;
      await readLatest();
    }
    feedback(String(error), true, tab);
  }
  busy.delete(key);
  shownSwarm = null;
  if (view !== tab || saving || pressed || fieldActive()) return; // catchUp() follows
  // Snapshots on the way may have moved the focus. Only now is it clear what
  // took the place of the pressed control, unless the user went elsewhere.
  const here = document.activeElement;
  const waiting = here === document.body || here === main || [from, ...heirs(from || '')].includes(here.dataset.key);
  if (command === 'sync_clis' && waiting && snapshot.swarm?.review) {
    render('instructions');
    content.querySelector('.run-setup')?.scrollIntoView({ block: 'start' });
  } else render(from && waiting ? from : here.dataset.key);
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

function sync(data, clis, cli = null, choice) {
  const action = updateAction(data, choice);
  send('setup', 'sync', 'sync_clis', { cli, action }, result => {
    retrySetup = undefined;
    syncNotes = result.notices;
    // The command can return before the tray refresh reaches this page.
    if (snapshot?.swarm) snapshot.swarm.review = result.review;
    if (!result.review) restart.push(...clis.filter(c => c.state !== 'ready').map(c => c.cli));
  });
}

function control(swarm, action) {
  const doing = { stop: 'Stopping…', pause: 'Pausing…', resume: 'Resuming…' }[action];
  send(swarm.id, doing, 'control_swarm', { id: swarm.id, action },
    () => { if (action === 'stop') stopping.add(swarm.id); });
}

// --- Navigation

function visitSwarm(next) {
  place.top = main.scrollTop;
  place.focus = document.activeElement?.dataset.key;
  delete place.issue;
  place = { ...next, parent: place };
  if (!rejected) message = '';
  render('title', 0);
}

function leaveSwarm() {
  place = place.parent;
  render(place.focus, place.top);
}

// A live card may jump straight into a different run while a subpage is open.
function openSwarm(id) {
  if (place.parent) place = { page: 'overview' };
  visitSwarm({ page: 'run', id });
  if (place.parent.focus !== 'detail-' + id) place.parent.focus = 'swarm-' + id;
}

function openSwarmSettings() {
  visitSwarm({ page: 'settings' });
}

function openConnectedApps() {
  if (place.page === 'apps') return;
  if (place.page === 'run') place = { page: 'overview' };
  else if (place.page === 'keywords') place = place.parent;
  visitSwarm({ page: 'apps' });
  place.parent.focus = 'setup';
}

function swarmHeader(title, run = false) {
  content.dataset.detail = 'true';
  const back = button('back', 'run-back', place.parent.page === 'settings' ? 'Settings' : 'Swarm', leaveSwarm);
  back.prepend(icon('back'));
  const heading = el('h2', '', title);
  heading.dataset.key = 'title';
  heading.tabIndex = -1;
  return group('run-head' + (run ? ' run-number' : ''), back, heading);
}

function swarmLink(key, title, detail, click) {
  const link = button(key, 'run-row', '', click);
  link.append(el('span', 'run-label', title), el('span', 'run-value', detail), icon('next'));
  return link;
}

// --- Coding apps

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
  const row = button(key, 'run-row run-app', '', () => {
    place.cli = opened ? null : cli.cli;
    render(key);
    content.querySelector('.run-app-details')?.scrollIntoView({ block: 'nearest' });
  });
  row.setAttribute('aria-expanded', String(opened));
  if (provider) row.append(providerLogo(provider));
  const state = states[cli.state] || ['you', 'quiet', cli.state];
  row.append(el('span', 'run-label', name));
  if (cli.state === 'ready') row.append(el('span', 'run-value', state[2]));
  else row.append(status(state));
  row.append(icon(opened ? 'down' : 'next'));
  if (!opened) {
    if (cli.state === 'needs_you' && cli.reason) row.append(el('span', 'run-excerpt', sentence(cli.reason)));
    return row;
  }

  const panel = group('run-app-details');
  const { changes = [], notes = [] } = cli;
  if (cli.state === 'ready' && !notes.length) panel.append(el('p', '', name + ' is ready for swarms.'));
  else if (cli.reason && (cli.state !== 'out_of_date' || !changes.length)) panel.append(el('p', '', cli.reason));
  if (changes.length) panel.append(el('h4', '', 'What will change'), bullets(changes));
  if (notes.length) panel.append(el('h4', '', 'Good to know'), bullets(notes));
  const stuck = cli.state === 'needs_you' && !changes.length;
  if (stuck || (changes.length && settable.length > 1)) {
    panel.append(commandButton('sync-' + cli.cli, 'run-button', stuck || retrySetup === cli.cli ? 'Try again' : verb + ' only ' + name,
      working(data) && 'One moment…', () => sync(data, [cli], cli.cli)));
  }
  return group('', row, panel);
}

function bullets(texts) {
  const box = el('ul');
  box.append(...texts.map(text => el('li', '', text)));
  return box;
}

function renderSetup(data, fresh) {
  if (data.review) {
    const { review } = data;
    const target = data.clis.filter(c => !review.cli || c.cli === review.cli);
    const box = group('run-setup', el('h3', '', 'Review your instructions'),
      el('p', 'run-note', reviewLead(review)), instructionReview(review));
    if (working(data)) {
      const progress = el('p', 'run-note', 'Saving your choice…');
      progress.setAttribute('role', 'status');
      box.append(progress);
    } else box.append(group('run-actions',
      button('keep', 'run-button', 'Keep mine', () => sync(data, target, review.cli, 'keep')),
      button('apply', 'run-button primary', 'Apply', () => sync(data, target, review.cli, 'apply'))));
    content.append(box);
    return;
  }
  const settable = data.clis.filter(c => c.state === 'out_of_date' || (c.state === 'needs_you' && c.changes?.length));
  const states = fresh ? { ...setupStates, out_of_date: ['update', 'attention', 'Not set up'] } : setupStates;
  const ready = data.clis.every(c => c.state === 'ready');
  const title = ready ? 'Ready for swarms' : fresh ? 'Set up Swarmyard' : 'Coding apps';
  const box = group('run-setup', el('h3', '', title));
  if (fresh) box.append(el('p', 'run-note', 'Connect the coding apps on this Mac to share work between agents.'));
  const verb = fresh ? 'Set up' : 'Update';
  if (!ready) box.append(el('p', 'run-note', instructionReader(data.picker)));
  box.append(...data.clis.map(cli => setupRow(data, cli, states, settable, verb)));
  if (settable.length) {
    const waiting = working(data) && (busy.get('setup') === 'remove' ? 'Disconnecting…' : 'Setting up…');
    const all = commandButton('sync', 'primary run-button', retrySetup === null ? 'Try again' : verb + ' ' + together(settable), waiting, () => sync(data, settable));
    if (waiting) all.prepend(icon('wait'));
    const hint = el('p', 'run-note', waiting ? 'Checking your apps…'
      : (fresh ? 'Swarmyard backs up your settings before changing them. ' : '') + 'Select an app to see what changes.');
    if (waiting) hint.setAttribute('role', 'status');
    box.append(all, hint);
  }
  content.append(box);
}

function renderRestart(data) {
  const done = data.clis.filter(c => restart.includes(c.cli) && c.state === 'ready');
  if ((!done.length && !syncNotes.length) || working(data) || data.review) return;
  const note = group('run-restart', el('strong', '', done.length ? label(together(done)) + (done.length > 1 ? ' are ready' : ' is ready') : 'Check your apps'),
    ...updateNotes(syncNotes), ...(done.length ? [el('p', '', 'Restart any open sessions to use Swarmyard.')] : []),
    button('restarted', 'run-back', 'Got it', () => {
      restart = [];
      syncNotes = [];
      render('setup');
    }));
  note.setAttribute('role', 'status');
  content.append(note);
  if (!data.swarms.length && (view === 'pace' || place.page === 'apps')) renderExample(data, done);
}

function renderApps(data) {
  if (!data.clis.length && !data.review) return content.append(installHint());
  const fresh = isFresh(data);
  renderRestart(data);
  renderSetup(data, fresh);
  if (fresh || data.review) return;
  const count = data.clis.length;
  const scope = count === 3 ? 'all three apps' : count === 2 ? 'both apps' : names(data.clis);
  const action = count === 1 ? 'Disconnect' : 'Disconnect all';
  const remove = commandButton('remove-all', 'run-button run-danger', count === 1 ? action + ' ' + scope : action + ' apps',
    working(data) && (busy.get('setup') === 'remove' ? 'Disconnecting…' : 'Setting up…'), () => confirmChange({
      title: 'Disconnect ' + scope + '?',
      description: 'Swarmyard will remove its tools, instructions and keywords from ' + names(data.clis)
        + '. Your settings, runs and results stay on this Mac.',
      action,
      onConfirm: () => send('setup', 'remove', 'remove_from_clis', {}, () => { restart = []; syncNotes = []; }),
    }));
  content.append(group('run-disconnect', el('h3', '', 'Disconnect Swarmyard'),
    el('p', 'run-note', 'Remove the tools and instructions from ' + scope + '. Your swarms and results stay on this Mac.'), remove));
}

function installHint() {
  return el('p', 'empty', 'Install Claude Code, Codex or Antigravity. It will appear here automatically.');
}

// --- Runs

function runStatus(swarm, compact = false) {
  const started = Date.parse(swarm.started_at);
  const [, tone, text] = swarmStates[swarm.state] || ['you', 'quiet', swarm.state];
  const badge = group('run-badge ' + tone + ' run-' + swarm.state);
  badge.setAttribute('role', 'status');
  if (stopping.has(swarm.id)) badge.append('Stopping…');
  else if (swarm.why === 'pausing') badge.append('Pausing…');
  else if (swarm.state === 'running' && finite(started)) {
    badge.append(timed(() => {
      const elapsed = span(Math.max(0, now - started));
      return compact ? 'Running ' + elapsed : 'Running for ' + elapsed.replace(/(\d)m$/, '$1 min');
    }));
  } else badge.append(text);
  return badge;
}

function stepTitle(task) {
  return task.item || words(task.step);
}

function activeStep(swarm) {
  const tasks = swarm.tasks?.filter(t => t.state === 'running');
  return tasks?.length === 1 ? '“' + stepTitle(tasks[0]) + '”' : '';
}

function swarmReason(swarm, detail) {
  const box = group('run-reason');
  const { state, why } = swarm;
  if (stopping.has(swarm.id)) return box;
  if (why && why !== 'pausing' && why !== 'stopped by the user') box.append(el('p', '', sentence(why)));
  if (state === 'paused') {
    const time = Date.parse(swarm.resume_at);
    const next = el('p');
    next.append(finite(time)
      ? timed(() => time > now ? 'Resumes ' + when(time) : 'Waiting to resume')
      : 'Choose Resume to continue.');
    box.append(next);
  }
  if (state === 'stopped') {
    const cut = swarm.tasks?.filter(wasInterrupted);
    const retry = cut?.length === 1 ? 'retry “' + stepTitle(cut[0]) + '”' : 'continue';
    box.append(el('p', '', (swarm.done ? 'Completed work is saved. ' : '') + 'Resume to ' + retry + '.'));
  }
  if (detail && state === 'running' && !box.childNodes.length) {
    const waiting = swarm.tasks?.filter(t => t.state === 'waiting');
    if (why === 'pausing') box.append(el('p', '', 'Running steps will finish before the pause.'));
    else if (waiting?.length === 1) box.append(el('p', '', '“' + stepTitle(waiting[0]) + '” is waiting to start.'));
  }
  return box;
}

function swarmCount(swarm) {
  return el('span', 'run-count', swarm.done + ' of ' + swarm.total + ' done');
}

function confirmStop(swarm) {
  const step = activeStep(swarm);
  const effect = swarm.state === 'paused' ? (swarm.resume_at ? 'This swarm won’t resume automatically.' : 'The paused swarm will stop.')
    : (step || 'Active steps') + ' will stop now.';
  confirmChange({
    title: 'Stop “' + swarm.goal + '”?',
    description: effect + ' Completed work is saved. You can resume this swarm later.',
    action: 'Stop swarm',
    onConfirm: () => control(swarm, 'stop'),
  });
}

function swarmActions(swarm, detail = false) {
  const { id } = swarm;
  const row = group(detail ? 'run-actions' : 'run-controls');
  row.setAttribute('role', 'group');
  row.setAttribute('aria-label', swarm.goal);
  const doing = busy.get(id) || (stopping.has(id) && 'Stopping…');
  const primary = detail ? 'primary run-button' : 'run-button';
  function append(action, symbol) {
    if (!detail) {
      action.setAttribute('aria-label', action.textContent);
      action.title ||= action.textContent;
      action.replaceChildren(icon(symbol));
    }
    row.append(action);
  }
  if (isOpen(swarm) && doing !== 'Resuming…') {
    append(commandButton('stop-' + id, 'run-button', 'Stop', doing && (doing === 'Stopping…' ? doing : 'Stop'),
      () => confirmStop(swarm)), 'stop');
    if (swarm.state === 'running' && doing !== 'Stopping…') {
      const pausing = doing === 'Pausing…' || swarm.why === 'pausing';
      const pause = commandButton('pause-' + id, primary, 'Pause', pausing && 'Pausing…', () => control(swarm, 'pause'));
      pause.title = 'Pause after running steps finish';
      append(pause, 'pause');
    }
  }
  if (canResume(swarm) && doing !== 'Stopping…') append(resumeButton(swarm, primary), 'run');
  if (hasResult(swarm)) row.append(button('result-' + id, canResume(swarm) ? 'run-button' : primary,
    'Open result', () => openRunReport(swarm)));
  if (!detail) row.append(button('swarm-' + id, 'link', 'View run', () => openSwarm(id)));
  return row;
}

function resumeButton(swarm, classes) {
  const doing = busy.get(swarm.id);
  return commandButton('resume-' + swarm.id, classes, 'Resume', doing && (doing === 'Resuming…' ? doing : 'Resume'),
    () => control(swarm, 'resume'));
}

// The engine puts interrupted steps back in the waiting queue for Resume.
function wasInterrupted(task) {
  return task.state === 'waiting' && task.why === 'cut off when the swarm was stopped';
}

function stepEntry(task, stopped) {
  const interrupted = stopped && wasInterrupted(task);
  const [symbol, tone, name] = interrupted ? swarmStates.stopped : stepStates[task.state] || ['you', 'quiet', task.state];
  const mark = stepMark(interrupted ? 'stopped' : task.state, symbol);
  const meta = group('run-meta');
  if (providers.includes(task.provider)) {
    const logo = providerLogo(task.provider);
    logo.alt = logo.title = label(task.provider);
    meta.append(logo);
  }
  if (task.model) meta.append(el('span', '', findModel(snapshot.config, task.model)?.name || words(task.model)));
  if (task.round > 1) meta.append(el('span', 'run-round', 'Round ' + task.round));
  const text = group('run-step-text', el('span', '', stepTitle(task)), meta);
  if (task.why && !interrupted) text.append(el('p', 'run-note', task.why));
  const row = group('run-step ' + tone + ' run-' + task.state, mark, text, el('span', 'run-state', name));
  row.setAttribute('role', 'listitem');
  return row;
}

function runSteps(swarm) {
  const tasks = swarm.tasks || [];
  const box = group('run-steps');
  if (!tasks.length) return box;
  box.setAttribute('role', 'list');
  box.setAttribute('aria-label', 'Steps');
  const steps = new Map();
  for (const task of tasks) {
    if (!steps.has(task.step)) steps.set(task.step, []);
    steps.get(task.step).push(task);
  }
  for (const [step, parts] of steps) {
    const grouped = parts.length > 1 || parts[0].item;
    if (grouped) {
      const done = parts.filter(t => t.state === 'done').length;
      const heading = group('run-step-name', el('h4', '', words(step)), el('span', '', done + ' of ' + parts.length + ' done'));
      box.append(heading);
    }
    box.append(...parts.map(task => stepEntry(task, swarm.state === 'stopped')));
  }
  return box;
}

function runDisclosure(key, classes, expanded, change) {
  const toggle = button(key, classes, '', () => {
    change();
    render(key);
    document.activeElement.scrollIntoView({ block: 'nearest' });
  });
  toggle.setAttribute('aria-expanded', String(expanded));
  return toggle;
}

function activeSteps(id, tasks) {
  const box = group('run-tasks');
  const done = tasks.filter(task => task.state === 'done');
  const priority = { running: 0, failed: 1, conflict: 1, waiting: 2 };
  const pending = tasks.filter(task => task.state !== 'done');
  pending.sort((a, b) => (priority[a.state] ?? 3) - (priority[b.state] ?? 3));
  function rows(steps) {
    const list = group('run-steps', ...steps.map(task => stepEntry(task, false)));
    list.setAttribute('role', 'list');
    return list;
  }
  if (pending.length) box.append(rows(pending));
  if (done.length) {
    const shown = trayRuns.doneOpen(id);
    const fold = runDisclosure('done-' + id, 'run-fold', shown, () => trayRuns.showDone(id, !shown));
    fold.append(agentPile(done), 'Done (' + done.length + ')', icon(shown ? 'down' : 'next'));
    box.append(fold);
    if (shown) box.append(rows(done));
  }
  return box;
}

function runProgress(swarm, tasks) {
  const progress = group('run-progress');
  // Keep the plan order even when the working rows move to the front.
  if (tasks.length) {
    const track = group(tasks.length > 24 ? 'run-track dense' : 'run-track');
    track.setAttribute('aria-hidden', 'true');
    track.append(...tasks.map(task => el('span', task.state)));
    progress.append(track);
  }
  progress.append(swarmCount(swarm));
  return progress;
}

function activeSwarm(swarm) {
  const { id, tasks = [] } = swarm;
  const expanded = trayRuns.open(id);
  const open = runDisclosure('toggle-' + id, 'run-open', expanded, () => trayRuns.toggle(id));
  open.title = swarm.goal;
  const project = group('run-project', folder(swarm.project));
  const failed = tasks.filter(task => task.state === 'failed').length;
  if (failed && !expanded) project.append(el('strong', 'run-failed-count', failed + ' failed'));
  project.append(runStatus(swarm, true));
  open.append(group('run-title', el('span', 'run-goal', swarm.goal), icon(expanded ? 'down' : 'next')),
    project, runProgress(swarm, tasks));
  const row = group('run-active', group('run-top', open, swarmActions(swarm)));
  if (expanded) row.append(swarmReason(swarm, false), activeSteps(id, tasks));
  return row;
}

function pastSwarm(swarm) {
  const { id, goal } = swarm;
  const [symbol, tone, text] = swarmStates[swarm.state] || ['you', 'quiet', swarm.state];
  const result = hasResult(swarm);
  const open = button('swarm-' + id, 'run-recent-open ' + tone, '', () => result ? openRunReport(swarm) : openSwarm(id));
  open.title = (result ? 'Open result' : 'View run') + ' — ' + goal;
  const detail = group('run-meta', el('strong', tone, text));
  if (isNew(swarm)) detail.append(el('strong', 'run-new', 'Unread'));
  if (swarm.state === 'failed' && swarm.why) detail.append(el('span', 'run-excerpt', sentence(swarm.why)));
  else detail.append(folder(swarm.project));
  open.setAttribute('aria-label', [result ? 'Open result' : 'View run', goal, ...Array.from(detail.children, node => node.textContent)].join(', '));
  open.append(stepMark(swarm.state, symbol), group('run-recent-text', el('span', 'run-excerpt', goal), detail));
  const ended = Date.parse(swarm.finished_at || swarm.started_at);
  if (finite(ended)) open.append(timed(() => ago(ended)));
  open.append(icon('next'));
  const row = group('run-recent', open);
  row.setAttribute('role', 'group');
  row.setAttribute('aria-label', goal);
  if (result) {
    const inspect = button('detail-' + id, 'run-inspect', '', () => openSwarm(id));
    inspect.title = 'View run';
    inspect.setAttribute('aria-label', 'View run, ' + goal);
    inspect.append(icon('list'));
    row.append(inspect);
  }
  if (canResume(swarm)) row.append(resumeButton(swarm, 'run-button'));
  return row;
}

function renderOne(swarm) {
  const header = swarmHeader('Run ' + place.id, true);
  if (!swarm) {
    content.append(header, el('p', 'empty', 'This swarm is no longer in the list.'));
    return;
  }
  const project = group('run-project', folder(swarm.project));
  const started = Date.parse(swarm.started_at);
  if (finite(started)) project.append(timed(() => 'Started ' + when(started)));
  content.append(group('run-cover', header, el('h3', 'run-goal', swarm.goal), project));
  const info = group('run-info', group('run-summary', runStatus(swarm), swarmCount(swarm)), swarmReason(swarm, true));
  const finished = Date.parse(swarm.finished_at);
  if (finite(finished)) {
    const duration = finite(started) && finished >= started ? ' after ' + span(finished - started) : '';
    info.append(timed(() => (swarm.state === 'done' ? 'Finished ' : 'Ended ') + when(finished) + duration));
  }
  if (swarm.branch) info.append(group('run-branch', 'Local branch ', el('code', '', swarm.branch)),
    el('p', 'run-note', 'Nothing was merged or pushed.'));
  const body = group('run-detail', info, runSteps(swarm), swarmActions(swarm, true));
  if (swarm.state === 'running' && !stopping.has(swarm.id) && swarm.why !== 'pausing') {
    const step = activeStep(swarm);
    body.append(el('p', 'run-note', 'Pause lets ' + (step || 'running steps') + ' finish first.'));
  }
  content.append(body);
}

// --- First request

function exampleWord(data, ready) {
  const strong = data.keywords?.built_in.filter(k => k.on && k.strength === 'strong') || [];
  const shared = strong.find(k => k.word !== 'ultracode' || data.ultracode !== 'claude');
  return shared?.word || data.keywords?.added[0] || (ready.some(c => c.cli !== 'claude') && strong[0]?.word);
}

async function copyRequest(text, note) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    // Older WebViews can still copy a selected field on a user gesture.
    if (!note.isConnected) return;
    const field = el('textarea', 'run-clipboard');
    const focus = document.activeElement;
    field.value = text;
    field.readOnly = true;
    note.after(field);
    field.select();
    let copied = false;
    try {
      copied = document.execCommand('copy');
    } catch {
      // The visible request remains selectable.
    } finally {
      field.remove();
      focus?.focus({ preventScroll: true });
    }
    if (!copied) {
      note.textContent = 'Select the request and press ⌘C to copy.';
      return resize();
    }
  }
  note.textContent = 'Copied. Paste in your coding app.';
  resize();
}

function renderExample(data, ready) {
  const word = exampleWord(data, ready);
  if (!word) {
    content.append(el('p', 'run-note', data.keywords
      ? 'Turn on a keyword under “Always start a swarm” in Swarm settings to request a swarm.'
      : 'Keywords are unavailable.'));
    return;
  }
  const apps = group('run-apps');
  const eligible = word === 'ultracode' && data.ultracode === 'claude' ? ready.filter(c => c.cli !== 'claude') : ready;
  for (const cli of eligible) {
    const host = hosts[cli.cli];
    const app = el('span', '', host?.name || cli.cli);
    if (host) app.prepend(providerLogo(host.provider));
    apps.append(app);
  }
  const request = word === 'swarm' ? 'Review my login code, just swarm it.'
    : data.keywords.added.includes(word) ? 'Review my login code with ' + word + '.'
    : 'Review my login code, ' + word + '.';
  const note = el('span', '', 'Paste in your coding app');
  note.setAttribute('role', 'status');
  const copy = button('copy-request', 'primary run-button', 'Copy request', () => copyRequest(request, note));
  content.append(group('run-example',
    el('h3', '', eligible.length > 1 ? '1   Open a project in one of these apps' : '1   Open a project in this app'), apps,
    el('h3', '', '2   Send this request in the project chat'),
    group('run-request', el('p', '', request), group('run-copy', copy, note)),
    el('p', 'run-note', 'Once the swarm starts, follow its progress and open the result here.')));
}

// --- Keywords

function setKeyword(word, on, options) {
  save([{ op: 'set_keyword', word, on }], options);
}

function renderKeywords(data) {
  const { keywords } = data;
  if (!keywords) return content.append(hint('Keywords are unavailable.'));
  const box = group('keywords run-words');
  const added = keywords.added;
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
  box.append(el('h3', '', 'Always start a swarm'),
    el('p', 'run-note', 'Add a word or phrase to request a swarm directly.'),
    group('row run-add', field, button('add-word', 'primary run-button', 'Add', add)));
  for (const [i, word] of added.entries()) {
    const next = added[i + 1] || added[i - 1];
    const remove = rowAction('remove-word-' + word, 'remove', 'Remove ' + word, () =>
      setKeyword(word, false, { focus: next ? 'remove-word-' + next : 'keyword' }));
    box.append(group('row run-word', el('span', 'run-label', word), remove));
  }
  for (const strength of ['strong', 'weak']) {
    const builtIn = keywords.built_in.filter(k => k.strength === strength);
    if (!builtIn.length) continue;
    if (strength === 'weak') box.append(el('h3', 'run-optional', 'Let the agent decide'));
    for (const { word, on } of builtIn) {
      const control = toggle('word-' + word, word, !!on, () => setKeyword(word, !on));
      control.className = 'run-row';
      const text = el('span', 'run-label', word);
      if (word.toLowerCase() === 'ultracode' && data.ultracode) {
        const owner = data.ultracode === 'claude' ? 'Claude' : 'Swarmyard';
        const note = el('span', 'run-caption', 'Handled by ' + owner + ' in Claude Code');
        note.id = 'run-ultracode-note';
        control.setAttribute('aria-describedby', note.id);
        text.append(note);
      } else if (strength === 'strong') control.prepend(el('span', 'run-value', 'Built in'));
      control.prepend(text);
      box.append(control);
    }
  }
  content.append(box);
}

// --- Settings

function swarmSetting(name, detail, value, menu) {
  const text = el('span', 'run-label', name);
  text.append(el('span', 'run-caption', detail));
  return group('row run-setting', text, picker(null, value, menu));
}

function appSummary(data, ready) {
  const notes = data.clis.filter(c => c.notes?.length);
  if (ready.length < data.clis.length) return 'Check setup';
  if (notes.length) return 'Check ' + names(notes);
  return ready.length + (ready.length === 1 ? ' app ready' : ' apps ready');
}

function renderSwarmSettings(data, ready) {
  const word = { swarmyard: 'Swarmyard', claude: 'Claude’s own' };
  const chosen = busy.get('ultracode') || data.ultracode;
  const ultracode = select('ultracode', '“Ultracode” in Claude Code starts', Object.entries(word), chosen, choice =>
    send('ultracode', choice, 'set_ultracode', { choice }));
  ultracode.disabled = working(data);
  const settings = group('run-settings', agentLimitsLink(data));
  if (data.keywords) {
    const enabled = data.keywords.built_in.filter(k => k.on).length + data.keywords.added.length;
    settings.append(swarmLink('keywords', 'Keywords', enabled + ' on', () => visitSwarm({ page: 'keywords' })));
  }
  if (!data.keywords?.built_in.some(k => k.word.toLowerCase() === 'ultracode' && !k.on)) {
    settings.append(swarmSetting('“Ultracode” starts', 'When you type it in Claude Code', word[chosen] || 'Not set', ultracode));
  }
  settings.append(swarmLink('setup', 'Connected apps', appSummary(data, ready), openConnectedApps));
  content.append(settings);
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

function renderOverview(data, ready, active) {
  const past = data.swarms.filter(s => !isOpen(s));
  if (active.length) {
    const heading = group('run-section', el('h2', '', 'Active (' + active.length + ')'));
    if (!trayRuns.compact && active.length > 1) {
      const all = active.every(s => trayRuns.open(s.id));
      heading.append(button('toggle-all', 'link', all ? 'Collapse all' : 'Expand all', () => {
        for (const swarm of active) trayRuns.set(swarm.id, !all);
        render('toggle-all');
      }));
    }
    content.append(heading, ...active.map(activeSwarm));
  } else if (!past.length && !data.error) {
    const note = ready.length ? 'Start one in your coding app.' : 'Connect a coding app to get started.';
    content.append(group('run-intro', el('h2', 'run-goal', 'No swarms yet'), el('p', 'run-note', note)));
  }
  if (data.error) content.append(el('p', 'alert', data.error));
  renderRestart(data);
  if (past.length) {
    const heading = group('run-section', el('h2', '', 'Recent'));
    if (past.length > 4) {
      heading.append(button('history', 'link', place.all ? 'Show fewer' : 'View all', () => {
        place.all = !place.all;
        render('history');
      }));
    }
    const shown = place.all ? past : past.slice(0, 4);
    content.append(group('run-history', heading, ...shown.map(pastSwarm)));
  }
  const fresh = isFresh(data);
  if (!data.clis.length) content.append(installHint());
  else if (fresh) renderSetup(data, true);
  else if (!data.swarms.length) renderExample(data, ready);
  if (!fresh && data.clis.length > ready.length) {
    content.append(swarmLink('setup', 'Check app setup', names(data.clis.filter(c => c.state !== 'ready')), openConnectedApps));
  }
  const summary = ready.length === data.clis.length ? appSummary(data, ready) : '';
  const settings = swarmLink('swarm-settings', 'Swarm settings', summary, openSwarmSettings);
  content.append(group('run-footer', settings), agentLimitsLink(data));
}

function renderSwarm() {
  const { swarm } = snapshot;
  if (!swarm) {
    if (place.parent) content.append(swarmHeader('Swarm'));
    content.append(el('p', 'empty', 'Swarms aren’t available yet.'));
    return;
  }
  const data = swarmData(swarm);
  for (const id of stopping) {
    if (!data.swarms.some(s => s.id === id && isOpen(s))) stopping.delete(id);
  }
  const ready = data.clis.filter(c => c.state === 'ready');
  const active = data.swarms.filter(isOpen);
  trayRuns.sync(active.map(s => s.id));
  if (place.page === 'overview') return renderOverview(data, ready, active);
  if (place.page === 'report') return renderRunReport();
  if (place.page === 'limits') return renderAgentLimits();
  if (place.page === 'run') {
    renderOne(data.swarms.find(s => s.id === place.id));
    if (data.error) content.append(el('p', 'alert', data.error));
    return;
  }
  const titles = { settings: 'Swarm settings', apps: 'Connected apps', keywords: 'Keywords' };
  content.append(swarmHeader(titles[place.page]));
  if (data.error) content.append(el('p', 'alert', data.error));
  if (place.page === 'apps') renderApps(data);
  else if (place.page === 'keywords') renderKeywords(data);
  else renderSwarmSettings(data, ready);
}

// If a snapshot removed the focused action, focus its replacement.
function heirs(key) {
  const [, what, name] = /^([^-]*)-?(.*)$/.exec(key);
  if (['stop', 'pause', 'resume', 'result', 'swarm', 'toggle', 'done', 'detail'].includes(what)) {
    return ['resume-', 'pause-', 'stop-', 'result-', 'swarm-'].map(start => start + name).concat('back', 'swarm-settings');
  }
  if (place.page === 'keywords') return ['keyword', 'back'];
  return ['instructions', 'restarted', 'sync', 'setup', 'swarm-settings', 'back'];
}

function closeRow() {
  const { cli } = place;
  if (!cli) return false;
  place.cli = null;
  render('cli-' + cli);
  return true;
}

function swarmEscape() {
  if (closeRow()) return true;
  if (!place.parent) return false;
  leaveSwarm();
  return true;
}
