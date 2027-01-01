'use strict';

const dwell = 5000;
const farewell = 8000;
// Long enough to come back after slipping off the edge.
const grace = 300;
let entries = new Map();
let capacity = swarmLoad([]);
let expandedUntil = 0;
// Explicitly minimized cards stay compact across updates until clicked or idle.
let minimized = false;
// A dock never expands because an agent started or changed state.
let dock = false;
let hoverEnabled = false;
let cardPreferences;
let pinned = false;
let peek = false;
let tuckedQuestion;
const currentQuestion = () => setup ? 'setup:' + setup.key : notices.length ? 'notice:' + notices[0].id
  : offer ? 'offer:' + offer.id : null;
const questionVisible = () => !!currentQuestion() && tuckedQuestion !== currentQuestion();
function hideQuestion() { tuckedQuestion = currentQuestion(); }
let tuckTimer;
let pointerEpoch = 0;

function resetDock() {
  clearTimeout(tuckTimer);
  clearTimeout(hoverTimer);
  pointerEpoch++;
  pinned = false;
  peek = false;
  hovering = false;
  resetDockList();
}

function setCard(card) {
  const edge = card?.card_style;
  const preferences = JSON.stringify([card?.live_card, edge, card?.dock_hover]);
  if (preferences === cardPreferences) return false;
  cardPreferences = preferences;
  const side = edge === 'dock_left' ? 'left' : edge === 'dock_right' ? 'right' : '';
  resetDock();
  minimized = false;
  expandedUntil = 0;
  dock = !!side;
  hoverEnabled = !!card?.dock_hover;
  if (dock) document.body.dataset.dock = side;
  else delete document.body.dataset.dock;
  return true;
}
let hovering = false;
let confirmingOff = false;
let hoverTimer, deadline;
let received = false;
// The card about coding agents that are not set up, and how far setting up is.
let setup = null;
let setupStep = 'asked';
let setupError = '';
let setupNotes = [];
let focusSetup = false;
// The question about a new provider or model, and how far the answer is.
let offer = null;
let offerStep = 'asked';
let offerError = '';
let pickedLocal;
let focusQuestion = false;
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
  applyTheme(data.theme);
  const seed = setCard(data.card);
  syncClock(data.now);
  const next = new Map();
  const time = Date.now();
  for (const sent of data.groups) {
    // An agent gets its row when it joins, not when it is planned.
    const agents = sent.agents.filter(agent => agent.state !== 'waiting');
    const item = { ...sent, agents, waiting: sent.agents.length - agents.length };
    // The same task of the same project keeps its place, however often it is started.
    // Agents of one job already are one item, and another job can have the same name.
    let key = JSON.stringify(item.grouped ? [item.kind, item.id] : [item.kind, item.project, item.name]);
    // Two at once can share a name.
    if (next.has(key)) key += item.id;
    const old = entries.get(key);
    // Closed means this start of it; the next one shows again.
    // So does one that goes on, as a job does when its next agent starts.
    // That agent can also have failed before anybody saw it at work.
    const goesOn = old && !isOpen(old.item)
      && (isOpen(item) || agents.some(agent => !old.item.agents.some(a => a.id === agent.id)));
    const entry = { item, closed: old?.closed && old.item.id === item.id && !goesOn, expires: old?.expires };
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
      if (!minimized && (started || moved)) expandedUntil = time + dwell;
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
  capacity = { ...swarmLoad(data.groups), limit: data.at_once };
  observeActivity(data, seed);
  refresh();
}

function acceptSetup(card) {
  // A cleared card can arrive before the result of our own command.
  setup = card || (setupStep !== 'asked' && setup ? { ...setup, clis: [], review: null } : null);
  refresh();
}

async function runSetup(choice) {
  if (!setup || setupStep === 'running') return;
  const action = updateAction(setup, choice);
  const keyboard = !!document.activeElement.closest('.setup');
  setupStep = 'running';
  setupNotes = [];
  setupError = '';
  refresh();
  try {
    const result = await bridge.core.invoke('sync_clis', { cli: null, action });
    if (!setup) return;
    setup.review = result.review;
    setupNotes = result.notices;
    setupStep = result.review ? 'asked' : 'done';
  } catch (error) {
    setupError = String(error);
    setupStep = 'failed';
  }
  focusSetup = keyboard;
  refresh();
}

async function closeSetup() {
  // A hidden review is still available in Connected apps. Never mark it read.
  const key = setup?.clis.length && !setup.review && setupStep === 'asked' ? setup.key : null;
  if (setup) await invoke('setup_close', { key });
  setup = null;
  setupStep = 'asked';
  setupNotes = [];
  setupError = '';
  refresh();
}

function closeAction(click, name = 'Close') {
  const close = action('close', click);
  close.setAttribute('aria-label', name);
  close.append(icon('cross'));
  return close;
}

function nudge(title, body, close) {
  const header = el('header');
  header.append(group('brand', el('span', 'mark'), 'Swarmyard'));
  if (close) header.append(close);
  const section = el('section', 'notice');
  section.append(header, el('h2', '', title), body);
  return section;
}

function choice(classes, text, click) {
  const button = action(classes, click);
  button.textContent = text;
  return button;
}

function failure(text) {
  const error = el('p', 'danger', text);
  error.setAttribute('role', 'alert');
  return error;
}

function setupSection() {
  const { fresh, clis, review, picker } = setup;
  const names = list => list.map(c => hosts[c.cli].name).join(', ').replace(/, ([^,]*)$/, ' and $1');
  const open = clis.filter(c => c.state === 'out_of_date' || c.changes.length);
  const yours = clis.filter(c => c.state === 'needs_you');
  const done = setupStep === 'done';
  const running = setupStep === 'running';
  const failed = setupStep === 'failed';
  const title = review ? 'Review your instructions'
    : done ? (clis.length ? 'Almost ready' : 'Swarmyard is ready')
    : fresh ? 'Connect your coding apps'
    : open.length || failed ? 'Update your coding apps' : 'Swarmyard needs your help';
  const body = group('setup');
  const buttons = group('buttons');
  if (review) {
    body.append(el('p', '', reviewLead(review)), instructionReview(review));
    if (!running) buttons.append(choice('primary', 'Apply', () => runSetup('apply')),
      choice('secondary', 'Keep mine', () => runSetup('keep')));
  } else {
    if (done) {
      body.setAttribute('role', 'status');
      body.append(...updateNotes(setupNotes));
      if (!open.length) body.append(el('p', '', 'Restart your open sessions. Then end a request with “just swarm it”.'));
    } else if (fresh) body.append(el('p', '', 'Connect ' + names(clis) + ' to start a swarm.'));
    else if (open.length) body.append(el('p', '', names(open) + (open.length > 1 ? ' need' : ' needs') + ' an update to work with this version.'));
    for (const cli of yours) if (cli.reason) body.append(el('p', '', hosts[cli.cli].name + ' — ' + cli.reason));
    if (open.length || failed) {
      if (!done || picker) body.append(el('p', '', instructionReader(picker)));
      if (!running) buttons.append(choice('primary', failed || done ? 'Try again' : fresh ? 'Connect apps' : 'Update', () => runSetup()));
    }
    if (done && !open.length) buttons.append(choice('primary', 'Got it', closeSetup));
    if (!running && (!done || clis.length)) {
      buttons.append(choice('secondary', fresh || !open.length ? 'Open setup' : 'What changes?', () => invoke('setup_open')));
    }
  }
  if (setupError) body.append(failure(setupError));
  if (running) {
    const progress = group('setup-progress', el('span', 'ring'), review ? 'Saving your choice…' : 'Checking your apps…');
    progress.setAttribute('role', 'status');
    body.append(progress);
  } else body.append(buttons);
  return nudge(title, body, !running && closeAction(closeSetup, review ? 'Review later in Connected apps' : 'Close'));
}

function acceptOffer(next) {
  // A new question waits behind the answer until the user closes it.
  if (offerStep !== 'asked') return;
  if (next?.id !== offer?.id) {
    offerError = '';
    pickedLocal = undefined;
  }
  offer = next;
  refresh();
}

async function adopt() {
  if (offerStep !== 'asked') return;
  const selected = localSelection(offer, pickedLocal);
  if (isLocal(offer.provider) && !selected) return;
  const keyboard = !!document.activeElement.closest('[data-offer]');
  offerStep = 'running';
  offerError = '';
  refresh();
  try {
    await bridge.core.invoke('offer_accept', { id: offer.id, ...(selected && { selected }) });
    offerStep = 'done';
  } catch (error) {
    offerError = String(error);
    offerStep = 'asked';
  }
  // The disabled buttons lost focus while the command was running.
  focusQuestion = keyboard;
  refresh();
}

async function closeOffer(forGood) {
  if (!offer || !['asked', 'done'].includes(offerStep)) return;
  const done = offerStep === 'done';
  offerStep = 'closing';
  try {
    if (!done) await bridge.core.invoke('offer_close', { id: offer.id, forGood: forGood || isNews(offer) });
    offerError = '';
    offer = null;
    pickedLocal = undefined;
    offerStep = 'asked';
    // An event that arrives after this request wins over its snapshot.
    const next = await bridge.core.invoke('offer_snapshot').catch(() => null);
    if (!offer) offer = next;
  } catch (error) {
    offerError = String(error);
    offerStep = 'asked';
  }
  refresh();
}

const isNews = offer => offer.kind !== 'provider' && !offer.changes.length;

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

function providerQuestion(body, done) {
  const { company, product } = providerFact(offer.provider);
  if (done) {
    body.append(el('p', '', 'You can undo this change in Config.'));
    return product + ' added';
  }
  if (isLocal(offer.provider)) {
    const selected = localSelection(offer, pickedLocal);
    if (offer.local_models.length === 1 && selected) {
      body.append(el('p', '', localModelName(offer.provider, offer.local_models[0])));
    } else {
      const menu = localModelMenu(offer.provider, offer.local_models, selected, choice => {
        pickedLocal = choice || null;
        body.querySelector('.primary').disabled = !choice;
      });
      menu.disabled = offerStep !== 'asked';
      body.append(menu);
    }
    body.append(el('p', '', localUse));
    return 'Add ' + product + '?';
  }
  const models = offer.models.join(', ');
  const use = offer.state === 'name_only'
    ? 'You can request ' + models + ' by name. Swarmyard can’t read the quota, so it assigns work on its own only while no main provider is in use.'
    : 'Swarmyard will use ' + models + ' when no main provider at that level can stay on pace.';
  body.append(el('p', '', use),
    el('p', '', company + ' will receive prompts and project files for that work.'),
    el('p', '', 'Restart any sessions opened before Swarmyard 0.2.16.'));
  return 'Add ' + product + '?';
}

function modelQuestion(body, done) {
  body.append(el('p', '', done ? 'New tasks will use this model. You can undo the change in Config.' : offer.why));
  if (!done) body.append(...replaced(offer.changes));
  return done ? offer.name + ' is in use' : offer.known && !isNews(offer) ? 'Switch to ' + offer.name + '?'
    : offer.company + ' released ' + offer.name;
}

function offerSection() {
  const done = offerStep === 'done';
  const running = offerStep === 'running' || offerStep === 'closing';
  const provider = offer.kind === 'provider';
  const body = group('setup');
  const title = provider ? providerQuestion(body, done) : modelQuestion(body, done);
  if (offerError) body.append(failure(offerError));
  const buttons = group('buttons');
  if (done || isNews(offer)) buttons.append(choice('primary', 'Got it', () => closeOffer(false)));
  else {
    const yes = provider ? (running ? 'Adding…' : 'Add') : (running ? 'Switching…' : 'Switch');
    buttons.append(choice('primary', yes, adopt));
    if (provider) buttons.append(choice('secondary', 'Not now', () => closeOffer(false)));
    buttons.append(choice('secondary', provider ? 'No' : 'No, keep mine', () => closeOffer(true)));
  }
  for (const button of buttons.children) button.disabled = running;
  if (!done && provider && isLocal(offer.provider) && !localSelection(offer, pickedLocal)) {
    buttons.firstChild.disabled = true;
  }
  body.append(buttons);
  const card = nudge(title, body, !running && closeAction(() => closeOffer(false), done || isNews(offer) ? 'Close' : 'Ask me later'));
  card.dataset.offer = offer.id;
  return card;
}

document.addEventListener('keydown', event => {
  if (event.key === 'Enter' && event.repeat) event.preventDefault();
  if (!event.defaultPrevented && event.key === 'Escape' && !event.repeat && !confirmation.open && content.querySelector('[data-offer]')) closeOffer(false);
});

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

function noticeWords(notice) {
  const { wish, gap } = notice;
  const room = ['At current rates, you should have AI access for the next 7 days.'];
  const from = Date.parse(gap?.from);
  const until = Date.parse(gap?.until);
  // The card does not know how many plans there are, so the words fit one and more.
  const runsOut = verb => finite(from) && finite(until)
    ? ['At this rate AI access ' + verb + ' ', strong(usageTime(from)),
      '. Back ', strong(calendarTime(until)), '.']
    : ['A lighter mode can help AI access last until the next reset.'];
  const save = wish?.why === 'save';
  const to = modeName(wish?.to || notice.to);
  if (notice.kind === 'suggest') {
    if (save) return ['Switch to ' + to + ' for now?', runsOut('runs out'), 'Switch to ' + to, 'Not now'];
    if (wish.why === 'room') return ['Back to ' + to + '?', room, 'Switch back', 'Stay on ' + modeName(notice.from)];
    return ['Room for ' + to, [to + ' uses stronger models and larger swarms. It uses quota faster.'],
      'Switch to ' + to, 'Keep ' + modeName(notice.from)];
  }
  if (notice.kind === 'switched') return ['Switched to ' + to, save ? runsOut('would run out') : room, 'Undo', 'OK'];
  if (notice.kind === 'burn_ended') return ['Burn has ended', ['New agents will use ' + to + ' again.']];
  const { name, stand } = notice;
  const limit = Date.parse(notice.limit_at);
  const reset = Date.parse(notice.resets_at);
  const resets = reset > now ? [' ', strong(resetDescription(reset)), '.'] : [];
  if (stand === 'lasts') return [name + ' is back on track', ['It should last until reset.', ...resets]];
  if (stand === 'at_limit') return [name + ' is at its limit', ['Nothing is left for now.', ...resets]];
  return [name + ' is likely to run out', [...limit > now
    ? ['Limit likely ', strong(when(limit) + ', in ' + inHours(limit - now) + '.', 'warm')] : ['Usage is faster than the plan allows.'], ...resets]];
}

function noticeSection(notice) {
  const [title, words, yes, no] = noticeWords(notice);
  const dismiss = () => answer(notice.id, false);
  const accept = () => answer(notice.id, true);
  const text = el('p');
  text.append(...words);
  const body = group('setup', text);
  if (noticeError) body.append(failure(noticeError));
  if (notice.kind === 'switched') {
    const undo = choice('secondary', yes, accept);
    undo.prepend(icon('undo'));
    body.append(group('buttons', choice('primary', no, dismiss), undo));
  } else if (yes) body.append(group('buttons', choice('primary', yes, accept), choice('secondary', no, dismiss)));
  else body.append(group('buttons', choice('secondary', 'Got it', dismiss)));
  const section = nudge(title, body, closeAction(dismiss));
  section.dataset.key = 'notice-' + notice.id;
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

function shortTime(time) {
  return weekday.format(time) + ' ' + clock.format(time);
}

function burnSection(left) {
  const body = group('setup', el('p', '', burnText));
  if (noticeError && !notices.length) body.append(failure(noticeError));
  body.append(group('buttons', choice('primary', 'Add 1 hour', () => changeBurn('extend_burn')),
    choice('secondary', 'Turn off', () => changeBurn('end_mode'))));
  const section = nudge('Burn ends ' + shortTime(now + left), body);
  section.dataset.key = 'burn';
  section.querySelector('h2').title = inHours(left) + ' left';
  return section;
}

// Each outcome has its own lifetime. Retain dismissed IDs while the host
// keeps sending them, even after the last group has hidden the window.
function refresh() {
  clearTimeout(deadline);
  if (confirmingOff) return;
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
  if (dock && !visible.length && (pinned || peek)) resetDock();
  const useDock = dock && visible.length > 0;
  const expanded = useDock ? pinned || peek : (visible.length || burn) && (hovering || time < expandedUntil);
  if (!useDock && !hovering && expandedUntil > time) until = Math.min(until, expandedUntil);
  if (!hovering && finite(until)) deadline = setTimeout(refresh, until - time);
  if (tuckedQuestion !== currentQuestion() || focusQuestion) tuckedQuestion = null;
  const pendingNotice = setup || notice || offer;
  if (!visible.length && !burn && !pendingNotice) {
    hovering = false;
    expandedUntil = 0;
    minimized = false;
    return present(null);
  }
  if (useDock && (expanded || minimized || pendingNotice)) clearActivity();
  if (minimized) {
    if (pendingNotice && !useDock) {
      const review = action('face pill', expand);
      review.setAttribute('aria-expanded', 'false');
      review.append(el('span', 'mark'), 'Review update', icon('up'));
      return present(review);
    }
    return present(useDock ? dockView(visible, burn) : pill(visible, burn));
  }
  // What asks stays until it is answered; folded work is one line below it.
  const asks = setup ? setupSection() : notice ? noticeSection(notice) : offer ? offerSection() : null;
  const burns = burn ? [burnSection(burn)] : [];
  const panel = asks && useDock && !expanded
    ? (questionVisible() ? group('face sheet', asks) : null)
    : asks ? sheet(visible, !expanded, asks, ...burns)
    : expanded ? sheet(visible, false, ...burns) : null;
  present(useDock ? dockView(visible, burn, panel) : panel || pill(visible, burn));
}

function minimize() {
  if (dock) {
    minimized = true;
    return dismissDock();
  }
  resetDock();
  expandedUntil = 0;
  minimized = true;
  refresh();
}

function expand() {
  minimized = false;
  clearTimeout(hoverTimer);
  expandedUntil = Date.now() + dwell;
  refresh();
}

const pointed = () => bridge.core.invoke('live_pointed').catch(() => false);

// After each resize the web view says again that the pointer is here, where it
// last saw it. Only the system knows, or the card would open and close forever.
let asking = false;
async function arrive() {
  if ((minimized && !dock) || hovering || asking) return;
  const epoch = pointerEpoch;
  asking = true;
  const here = await pointed();
  asking = false;
  if (!here || epoch !== pointerEpoch || moving) return;
  hovering = true;
  clearTimeout(tuckTimer);
  if (dockFrame.isConnected) {
    if (dockHandle.matches(':hover')) hoverDock();
  } else if (setup || offer || notices.length || content.querySelector('.pill')) {
    hoverTimer = setTimeout(expand, 180);
  }
}
content.addEventListener('pointerenter', arrive);
// The pointer can really come after a false report, without entering again.
content.addEventListener('pointermove', arrive);
function leave() {
  pointerEpoch++;
  clearTimeout(hoverTimer);
  if (!hovering) return;
  hovering = false;
  if (dock && (peek || questionVisible())) {
    tuckDock();
  } else {
    expandedUntil = Date.now() + grace;
  }
  refresh();
}
content.addEventListener('pointerleave', () => { if (!moving) leave(); });

// A window without focus is not always told that the pointer left it.
async function checkPointer() {
  if (hovering && !moving && !await pointed()) leave();
}

function action(classes, click) {
  const node = el('button', classes);
  node.addEventListener('click', click);
  return node;
}

function count(agents, state) {
  return agents.filter(agent => agent.state === state).length;
}

function runningCount(items) {
  return items.reduce((sum, item) => sum + count(item.agents, 'running'), 0);
}

function activity(items) {
  const running = runningCount(items);
  if (items.every(item => item.state === 'paused')) return swarmStates.paused[2];
  if (running) return running + ' working';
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
    part.setAttribute('aria-label', part.title);
    part.append(strength(tier));
    if (known.length > 1) part.append(String(number));
    counts.append(part);
  }
  return [counts];
}

function pinDock() {
  minimized = false;
  clearTimeout(hoverTimer);
  clearTimeout(tuckTimer);
  pinned = true;
  peek = false;
  refresh();
}

function pill(entries, burn) {
  const items = entries.map(e => e.item);
  const button = action('face pill', expand);
  button.setAttribute('aria-expanded', 'false');
  if (burn) {
    button.append(flame(), el('span', 'burn-time', (items.length ? '' : 'Burn · ') + inHours(burn)));
    if (!items.length) return button;
    button.append(el('span', 'divider'));
  } else button.append(el('span', 'mark'));
  if (!items.some(isOpen)) button.append(summary(items));
  else {
    button.append(el('span', 'activity', activity(items)));
    if (items.every(item => item.state === 'paused')) button.append(icon('pause'));
    else button.append(...levelCounts(items));
  }
  return button;
}

// What a swarm or group used so far. Empty and not seen when nobody knows, so that
// a number that comes or goes is only another text.
function tokensUsed(item) {
  const used = item.tokens;
  const node = el('span', 'tokens');
  node.title = '';
  if (used?.known === 'at_end') {
    node.textContent = 'Counted at end';
    node.title = 'Tokens are counted when the work ends';
  } else if (used) {
    node.textContent = tokenCount(used.tokens, used.known === 'exactly') + ' tokens';
    node.title = used.tokens.toLocaleString('en') + ' tokens';
  }
  return node;
}

function copyTokens(node, next) {
  node.textContent = next.textContent;
  node.title = next.title;
}

// Token counts change every few seconds. A face with nothing else new keeps its
// buttons, so that none loses a press. Says whether it did.
function onlyTokensChanged(shown, next) {
  const copyAll = face => {
    const found = next.querySelectorAll('.tokens');
    face.querySelectorAll('.tokens').forEach((node, i) => found[i] && copyTokens(node, found[i]));
    return face;
  };
  if (!copyAll(shown.cloneNode(true)).isEqualNode(next)) return false;
  copyAll(shown);
  return true;
}

function summary(items) {
  const agents = items.flatMap(item => item.agents);
  const state = ['running', 'paused', 'failed', 'stopped', 'done'].find(s => items.some(item => item.state === s));
  const done = count(agents, 'done');
  const failed = count(agents, 'failed');
  const line = group('summary');
  if (state === 'running') line.append(el('span', 'running', activity(items)));
  else if (state === 'paused' || state === 'stopped' || (state === 'failed' && !failed) || (!done && !failed)) {
    line.append(status(swarmStates[state]));
  }
  if (done) line.append(el('span', 'done good', done + ' complete'));
  if (failed) line.append(el('span', 'danger', failed + ' failed'));
  const finished = Date.parse(items[0].finished_at);
  if (items.length === 1 && !isOpen(items[0]) && finite(finished)) {
    line.append(el('span', 'finished', 'Finished ' + shortTime(finished)));
  }
  return line;
}

// Keep project identity stable across agents and status changes.
function projectColor(project) {
  const colors = ['#52ba82', '#45b4b1', '#b6aa51', '#6689db', '#8bbb58', '#7b9fbb', '#409ddd', '#3cb4ce'];
  let index = 0;
  for (const char of project) index = (index * 3 + char.charCodeAt(0)) % colors.length;
  return colors[index];
}

function projectFace(item, provider) {
  const name = item.project_name || item.project?.split('/').pop() || label(item.kind);
  const words = name.replace(/([a-z])([A-Z])/g, '$1 $2').match(/[\p{L}\p{N}]+/gu) || [];
  const initials = words.length > 1 ? [...words[0]][0] + [...words[1]][0] : [...name].slice(0, 2).join('');
  const tile = el('span', 'project-face', initials.toUpperCase());
  tile.style.setProperty('--project', projectColor(item.project || name));
  tile.setAttribute('aria-hidden', 'true');
  if (providers.includes(provider)) {
    const badge = el('span', 'provider-badge');
    badge.append(providerLogo(provider));
    tile.append(badge);
  }
  return tile;
}

function taskDuration(ms) {
  const seconds = Math.floor(ms / 1000);
  return Math.floor(seconds / 60) + ':' + String(seconds % 60).padStart(2, '0');
}

function agentRow(item, agent, open) {
  const row = action('agent', open);
  const { provider, effort, state, level } = agent;
  const [symbol, tone, name] = stepStates[state];
  const task = projectText(item, agent.title?.trim()) || 'Agent';
  const called = dock ? modelName(agent) : agent.model || label(provider);
  const tierName = roles[level] || (dock ? 'Level unknown' : '');
  const effortName = effort ? label(effort) : (dock ? 'Effort unknown' : '');
  const effortDescription = effort ? effortName + ' effort' : effortName;
  const using = group('model', el('strong', '', called));
  const mark = stepMark(state, symbol);
  if (dock && state === 'running') {
    mark.querySelectorAll('circle').forEach((dot, i) => {
      dot.setAttribute('opacity', 1 - .08 * i);
      dot.style.setProperty('--delay', -120 * (i % 3 + Math.floor(i / 3)) + 'ms');
    });
  }
  const status = group('state ' + state + ' ' + tone, group('state-label', mark, name));
  const details = dock ? el('span', 'model-details') : using;
  if (tierName) {
    const tier = el('span', 'tier', tierName);
    if (roles[level]) tier.prepend(strength(level));
    details.append(tier);
  }
  if (effortName) details.append(el('span', 'effort', dock ? effortName : effortDescription));
  if (dock) using.append(details);
  const start = Date.parse(agent.started_at);
  const end = Date.parse(agent.finished_at || item.finished_at);
  if (finite(start) && (finite(end) || state === 'running')) {
    const format = dock ? taskDuration : span;
    const elapsed = timed(() => format(Math.max(0, (finite(end) ? end : now) - start)));
    elapsed.dataset.period = [start, end].join('/');
    elapsed.id = ['duration', item.kind, item.id, agent.id].join('-');
    row.setAttribute('aria-describedby', elapsed.id);
    status.append(elapsed);
  }
  row.dataset.key = rowKey(item, agent);
  row.title = [task, label(provider), called, tierName, effortDescription].filter(Boolean).join(', ');
  row.setAttribute('aria-label', [row.title, name].join(', '));
  const logo = dock ? providerLogo(provider, true) : projectFace(item, provider);
  row.append(logo, group('copy', el('span', 'task', task), using), status);
  return row;
}

// One item can hold several runs: without a chosen agent the popup lists them all.
function openRun(item, agent) {
  const id = item.grouped ? agent?.run_id ?? null : item.id;
  return invoke('live_open', { id, kind: item.kind });
}

function folderName(item) {
  const name = item.project_name?.split('/').pop() || label(item.kind);
  return item.folders > 1 ? name + ' and ' + (item.folders - 1) + ' more' : name;
}

// Project paths stay in memory for grouping, never in DOM keys or titles.
function projectText(item, text) {
  return item.project && item.project.length > 1
    ? text?.replaceAll(item.project, item.project_name?.split('/').pop() || label(item.kind)) : text;
}

function taskFor({ item }, limit, named) {
  const { agents } = item;
  const open = () => openRun(item);
  const task = group('work');
  const key = runKey(item);
  task.dataset.key = key;
  if (named) {
    const name = action('name', open);
    name.title = projectText(item, item.name) || label(item.kind);
    name.append(el('span', 'name-text', name.title), tokensUsed(item));
    task.append(name);
  }
  const priority = { failed: 0, running: 1, done: 2 };
  const overflow = agents.length > limit;
  const ordered = overflow ? [...agents].sort((a, b) => priority[a.state] - priority[b.state]) : agents;
  for (const agent of ordered.slice(0, limit)) task.append(agentRow(item, agent, () => openRun(item, agent)));
  if (overflow) {
    const more = action('more', open);
    more.textContent = '+' + (agents.length - limit) + ' more';
    task.append(more);
  }
  return task;
}

function sectionFor(tasks, folded) {
  const items = tasks.map(({ entry }) => entry.item);
  const goal = action('goal', () => openRun(items[0]));
  goal.title = folderName(items[0]);
  const [only, ...others] = items.map(item => projectText(item, item.name));
  goal.append(group('brand', el('span', 'mark'), el('span', 'folder', goal.title)));
  if (only && !others.length) goal.append(el('span', 'task-name', only));
  const line = summary(items);
  // Several in one project each have it beside their name.
  if (!others.length) line.append(tokensUsed(items[0]));
  goal.append(line);
  const close = closeAction(() => {
    const runs = new Set(items.map(runKey));
    for (const current of entries.values()) if (runs.has(runKey(current.item))) current.closed = true;
    refresh();
  }, 'Close ' + goal.title);
  if (dock) close.title = close.getAttribute('aria-label');
  const header = el('header');
  header.dataset.key = JSON.stringify(items.map(item => [item.kind, item.id]));
  header.append(goal, close);
  const section = el('section');
  section.append(header);
  const work = tasks.map(({ entry, limit }) => taskFor(entry, limit, others.length)).filter(task => task.childElementCount);
  if (work.length && !folded) section.append(group('tasks', ...work));
  return section;
}

function sheet(entries, folded, ...before) {
  if (dock && entries.length) return projectSheet(entries, folded, ...before);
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
    // A job can span folders, and another session's job in one of them is another job.
    const place = entry.item.grouped ? runKey(entry.item) : entry.item.project;
    if (!projects.has(place)) projects.set(place, []);
    projects.get(place).push({ entry, limit: limits[i] });
  });
  const finished = entries.length === 1 && !isOpen(entries[0].item) ? entries[0].item : null;
  const panel = group('face sheet', ...before, ...[...projects.values()].map(tasks => sectionFor(tasks, folded)),
    ...(folded || !entries.length ? [] : [footer(finished)]));
  const minimizeAll = action('minimize', minimize);
  minimizeAll.title = 'Minimize all';
  minimizeAll.setAttribute('aria-label', minimizeAll.title);
  minimizeAll.append(icon('remove'), dock ? el('span', '', minimizeAll.title) : minimizeAll.title);
  const first = panel.querySelector('header');
  first.insertBefore(minimizeAll, dock && first.querySelector('.goal') ? first.querySelector('.close') : null);
  return panel;
}

// Keep the window in place while the dialog is open, even if a run ends.
function turnOff() {
  confirmingOff = true;
  clearTimeout(deadline);
  confirmChange({
    title: 'Turn off the live card?',
    description: 'You can turn it on again in Settings.',
    action: 'Turn off',
    onConfirm() {
      confirmingOff = false;
      invoke('live_off');
      refresh();
    },
    onCancel() {
      confirmingOff = false;
      refresh();
    },
  });
}

function footer(finished) {
  const line = group('foot');
  if (finished) {
    line.classList.add('result');
    const text = finished.grouped ? 'View all' : finished.solo ? 'View run'
      : finished.kind === 'swarm' ? 'View swarm' : 'Open Swarmyard';
    const open = choice('primary', text, () => openRun(finished));
    open.dataset.key = 'finish-' + runKey(finished);
    line.append(open);
  } else if (!dock) line.append(el('span', '', 'Drag to move'));
  if (dock) {
    const pin = choice('link pin', pinned ? 'Unpin' : 'Pin open', togglePin);
    pin.setAttribute('aria-pressed', String(pinned));
    line.append(pin);
  }
  if (!dock || !finished) line.append(choice('link', 'Turn off card', turnOff));
  return line;
}

// The host moves the window until the button is let go. Meanwhile the card
// neither changes nor takes the release for a click.
let moving = null;
let pressed = null;
let moved = false;
content.addEventListener('pointerdown', event => {
  moved = false;
  pressed = event.button === 0 && !event.target.closest('select, .instruction-review') ? [event.screenX, event.screenY] : null;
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

async function change(face) {
  let old = content.firstElementChild;
  // The new face has the time of now, and a second that passed is no change.
  updateTimes();
  if (face?.dock) {
    hidden = false;
    return drawDock(face);
  }
  if (old === dockFrame && face) {
    old.remove();
    old = null;
  }
  if (!face) {
    if (old) {
      old.classList.add('leaving');
      await motion(old, { opacity: 1 }, { opacity: 0, transform: 'translate(8px,-5px)' }, 180);
      old.remove();
      if (old === dockFrame) {
        old.classList.remove('leaving');
        old.getAnimations().forEach(animation => animation.cancel());
      }
    }
    if (!hidden && pending === undefined) {
      hidden = true;
      await invoke('live_hide');
    }
    return;
  }
  hidden = false;
  if (old && onlyTokensChanged(old.lastElementChild, face)) {
    // A longer number can need another line, which the window has no room for yet.
    const shown = old.lastElementChild;
    const scroll = shown.scrollTop;
    old.classList.add('sizing');
    const { offsetWidth, offsetHeight } = old;
    old.classList.remove('sizing');
    shown.scrollTop = scroll;
    return resize(offsetWidth, offsetHeight);
  }
  const oldHeight = old?.firstElementChild.offsetHeight;

  const back = group('panel');
  const next = group('frame measuring', back, face);
  document.body.append(next);
  const width = next.offsetWidth;
  const height = next.offsetHeight;
  const newHeight = back.offsetHeight;
  await resize(Math.max(width, size.width), Math.max(height, size.height));
  if (pending !== undefined || confirmingOff) {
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
  const focused = document.activeElement;
  const oldReview = previous?.querySelector('.instruction-review');
  const newReview = face.querySelector('.instruction-review');
  const position = previous ? [...previous.querySelectorAll('button, select')].indexOf(focused) : -1;
  content.replaceChildren(next);
  next.classList.remove('measuring');
  if (previous && !changedMode) face.scrollTop = previous.scrollTop;
  const offerId = node => node?.querySelector('[data-offer]')?.dataset.offer;
  if (newReview && oldReview?.dataset.review === newReview.dataset.review) {
    newReview.scrollTop = oldReview.scrollTop;
    if (focused === oldReview) newReview.focus({ preventScroll: true });
  }
  if (position >= 0 && offerId(previous) === offerId(face) && !!oldReview === !!newReview) {
    const buttons = face.querySelectorAll('button, select');
    const target = buttons[position] || face.querySelector('.primary');
    if (target && !target.disabled) target.focus();
  }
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
      if (!confirmingOff) await change(current);
    }
  } finally {
    drawing = false;
    if (focusSetup) {
      focusSetup = false;
      content.querySelector('.instruction-review, .setup .primary')?.focus();
    }
    if (focusQuestion) {
      focusQuestion = false;
      content.querySelector('[data-offer] button:not(:disabled)')?.focus();
    }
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
  await bridge.event.listen('theme-changed', event => applyTheme(event.payload));
  await bridge.event.listen('dock-offset', event => {
    dockHandle.style.translate = '0 ' + event.payload + 'px';
  });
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
  await bridge.event.listen('focus-offer', () => {
    focusQuestion = true;
    expand();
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
