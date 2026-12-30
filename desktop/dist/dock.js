'use strict';

const dockFrame = $('#dock-template').content.firstElementChild;
const dockHandle = dockFrame.querySelector('.dock-handle');
const flyout = dockFrame.querySelector('.dock-flyout');
const stack = dockFrame.querySelector('.dock-stack');
const news = $('#dock-news');
const highlight = group('dock-highlight');
const runKey = item => JSON.stringify([item.kind, item.id]);
const rowKey = (item, agent) => JSON.stringify([item.kind, item.id, agent.id]);
const dockDuration = ms => ms < 60000 ? Math.floor(ms / 1000) + 's' : span(ms);
let focusAgent;
let returningFocus = false;

function modelName(agent) {
  // Local model identifiers can be paths. Only show display names.
  return agent.model && !/[\/\\\n]/.test(agent.model) ? agent.model : label(agent.provider) || 'Agent';
}

function resetDockList() {
  dockRuns.reset();
  queueFirst = false;
  detailedAgent = null;
  focusAgent = null;
  inspect(null);
}

function dismissDock() {
  spent = overHandle();
  hideQuestion();
  resetDock();
  clearActivity();
  returningFocus = true;
  dockHandle.focus({ preventScroll: true });
  returningFocus = false;
  refresh();
}

function previewDock() {
  clearTimeout(hoverTimer);
  clearTimeout(tuckTimer);
  tuckTimer = undefined;
  minimized = false;
  if (pinned || peek) return;
  peek = true;
  refresh();
}

function togglePin() {
  if (!pinned) return pinDock();
  pinned = false;
  previewDock();
  if (!hovering) tuckDock();
}

function tuckDock() {
  clearTimeout(tuckTimer);
  tuckTimer = setTimeout(() => {
    tuckTimer = undefined;
    if (pinned || confirmingOff || moving || hovering) return;
    if (keyboardDock && document.hasFocus() && dockFrame.querySelector(':focus-visible')) return;
    if (!peek && !questionVisible()) return;
    hideQuestion();
    peek = false;
    resetDockList();
    refresh();
  }, 290);
}

let keyboardDock = false;
dockFrame.addEventListener('pointerdown', () => { keyboardDock = false; }, true);
document.addEventListener('keydown', () => { keyboardDock = true; }, true);
window.addEventListener('blur', () => {
  if (!dockFrame.isConnected || pinned || confirmingOff) return;
  clearTimeout(hoverTimer);
  keyboardDock = false;
  spent = overHandle();
  hovering = false;
  pointerEpoch++;
  tuckDock();
});

// An inactive macOS window gets no hover from WebKit. The card asks the system
// where the pointer is and hit-tests it here: `.pointed` stands for :hover.
const pointerEvery = 80;
// Undefined until the card says where the pointer is: WebKit's events do until then.
let pointerAt;
let tracking;
let sampling = false;
let unsettled = 0;

let pointedButton = null;
let pointedRow = null;
let overStack = false;
// A press, click or Escape holds hover back until the pointer leaves the handle.
let spent = false;

function hovered(root, selector) {
  return root.querySelector(selector + '.pointed')
    || (pointerAt === undefined ? root.querySelector(selector + ':hover') : null);
}

const overHandle = () => dockHandle.classList.contains('pointed')
  || (pointerAt === undefined && dockHandle.matches(':hover'));

// What a hover would have told the page about the element under the pointer.
function point(hit) {
  const button = hit?.closest('button') ?? null;
  if (button !== pointedButton) {
    pointedButton?.classList.remove('pointed');
    pointedButton = button;
  }
  button?.classList.add('pointed');
  const row = hit?.closest('.agent') ?? null;
  if (row !== pointedRow) {
    pointedRow = row;
    inspect(inspectedRow());
  }
  const bubble = !!hit?.closest('.dock-bubble');
  if (bubble === overStack) return;
  overStack = bubble;
  if (bubble) cancelExpiry();
  else scheduleExpiry(3000);
}

function pointerGone() {
  point(null);
  spent = false;
  if (hovering) leave();
  else if (peek && !tuckTimer) tuckDock();
}

function stopTracking() {
  clearInterval(tracking);
  tracking = undefined;
  point(null);
  pointerAt = undefined;
  spent = false;
}

async function trackPointer() {
  if (!dockFrame.isConnected) return stopTracking();
  // A drag ends on the handle: it must not open what was only moved.
  if (moving) {
    spent = true;
    return;
  }
  if (sampling || drawing) return;
  sampling = true;
  const at = await pointed();
  sampling = false;
  // A bare true names no place.
  if (at === true || !dockFrame.isConnected || moving || drawing) return;
  if (!at) {
    if (at === null) pointerAt = null;
    return pointerGone();
  }
  const [x, y, width, height] = at;
  // The window has its new size a moment before the page does, and a hit test
  // then finds the wrong thing. A difference that stays is believed after all.
  const settled = Math.abs(width - innerWidth) <= 1 && Math.abs(height - innerHeight) <= 1;
  unsettled = settled ? 0 : unsettled + 1;
  if (unsettled && unsettled < 6) return;
  pointerAt = at;
  const hit = document.elementFromPoint(x, y);
  // The transparent part of the window is outside. A short grace period in
  // tuckDock lets the user cross the gap while the native window resizes.
  if (!hit?.closest('.dock-handle, .dock-flyout, .dock-bubble, dialog')) return pointerGone();
  const was = dockHandle.classList.contains('pointed');
  point(hit);
  const on = dockHandle.classList.contains('pointed');
  if (!on) {
    spent = false;
    if (was) clearTimeout(hoverTimer);
  }
  const arrived = !hovering;
  if (arrived) await arrive();
  // Only coming to the handle starts the delay. Staying there never restarts it.
  if (on && (!was || (arrived && hovering))) hoverDock();
}

function hoverDock() {
  clearTimeout(tuckTimer);
  if (!hoverEnabled || peek || pinned || moving || spent || returningFocus) return;
  clearTimeout(hoverTimer);
  hoverTimer = setTimeout(() => {
    if (moving || spent || !dockFrame.isConnected || confirmingOff) return;
    if (!(hovering && overHandle()) && !dockHandle.matches(':focus-visible')) return;
    previewDock();
  }, 280);
}

// arrive() checks live_pointed before trusting a pointer entry after a resize.
// Crossing from an activity bubble doesn't re-enter the native window.
dockHandle.addEventListener('pointerenter', () => { if (hovering) hoverDock(); });
dockHandle.addEventListener('pointerleave', () => {
  // Where the card can say where the pointer is, that alone counts.
  if (pointerAt !== undefined) return;
  spent = false;
  clearTimeout(hoverTimer);
});
dockHandle.addEventListener('pointerdown', () => {
  spent = true;
  clearTimeout(hoverTimer);
});
dockHandle.addEventListener('focus', () => {
  if (returningFocus || !dockHandle.matches(':focus-visible')) return;
  spent = false;
  hoverDock();
});
dockHandle.addEventListener('click', () => pinned ? dismissDock() : previewDock());
dockFrame.addEventListener('focusout', event => {
  if (dockFrame.contains(event.relatedTarget) || hovering) return;
  clearTimeout(hoverTimer);
  if (peek || questionVisible()) tuckDock();
});
document.addEventListener('keydown', event => {
  if (event.key !== 'Escape' || event.repeat || confirmation.open || !dockFrame.isConnected) return;
  if (!peek && !pinned && !activityEvents.length) return;
  event.preventDefault();
  dismissDock();
});

function dockView(visible, burn, panel = null) {
  const items = visible.map(entry => entry.item);
  const { working, queued } = capacity;
  const running = working + runningCount(items.filter(item => item.kind === 'run'));
  const failed = items.some(item => item.state === 'failed' || count(item.agents, 'failed'));
  const paused = items.every(item => item.state === 'paused');
  const stopped = items.some(item => item.state === 'stopped');
  const active = burn ? 'burn' : 'bars';
  const indicator = failed ? 'failed' : paused ? 'pause' : items.some(isOpen) ? active : stopped ? 'stop' : 'check';
  const state = { failed: 'Failed', pause: 'Paused', stop: 'Stopped', check: 'Complete' }[indicator];
  const title = [state, running + ' working', queued && queued + ' steps queued', burn && 'Burn ' + inHours(burn),
    pinned ? 'Click to close' : 'Click to open', 'Drag to move'].filter(Boolean).join('. ');
  return { dock: true, running, queued, indicator, title, panel };
}

function updateHandle({ running, queued, indicator, title, panel }) {
  const number = dockHandle.querySelector('.working');
  if (number.textContent !== String(running)) number.textContent = running;
  dockHandle.title = title;
  dockHandle.setAttribute('aria-label', title);
  dockHandle.setAttribute('aria-expanded', String(!!panel));
  // The mark stirs for a pin or a peek, not when a question opens the list.
  dockHandle.classList.toggle('open', pinned || peek);
  const signal = dockHandle.querySelector('.indicator');
  dockHandle.toggleAttribute('data-running', running > 0);
  const clock = dockHandle.querySelector('.queue-clock');
  if (queued && !clock) dockHandle.append(group('queue-clock', icon('wait')));
  if (!queued) clock?.remove();
  if (signal.dataset.state === indicator) return;
  signal.dataset.state = indicator;
  if (indicator === 'bars') signal.replaceChildren(...Array.from({ length: 5 }, () => el('i')));
  else if (indicator === 'failed') signal.textContent = '!';
  else if (indicator === 'burn') signal.replaceChildren(flame());
  else signal.replaceChildren(icon(indicator));
}

function inspect(row) {
  const previous = flyout.querySelector('.inspecting');
  if (previous !== row) previous?.classList.remove('inspecting');
  if (!row) return highlight.classList.remove('active');
  row.classList.add('inspecting');
  const rect = row.getBoundingClientRect();
  const box = flyout.getBoundingClientRect();
  // The highlight lies over the scrolled sheet: cut it to what the sheet shows.
  const view = row.closest('.sheet').getBoundingClientRect();
  const header = row.closest('.sheet').querySelector('.project-head:has(.agent-slots, .queue-total)');
  const top = Math.max(rect.top, view.top, header?.getBoundingClientRect().bottom ?? view.top);
  const height = Math.max(0, Math.min(rect.bottom, view.bottom) - top);
  highlight.classList.toggle('active', height > 0);
  highlight.style.transform = 'translate(' + (rect.left - box.left) + 'px,' + (top - box.top) + 'px)';
  highlight.style.width = rect.width + 'px';
  highlight.style.height = height + 'px';
}

function inspectedRow() {
  return hovered(flyout, '.agent') || flyout.querySelector('.agent:focus-visible');
}
flyout.addEventListener('pointerover', event => inspect(event.target.closest('.agent')));
flyout.addEventListener('pointerleave', () => inspect(inspectedRow()));
flyout.addEventListener('focusin', event => inspect(event.target.closest('.agent')));
flyout.addEventListener('focusout', () => inspect(hovered(flyout, '.agent')));
flyout.addEventListener('scroll', () => inspect(inspectedRow()), true);
window.addEventListener('resize', () => { if (!flyout.hidden) inspect(inspectedRow()); });

// Reconcile the list by run and agent, leaving unchanged buttons (and their
// focus, pointer and animation state) in the document. Each level has unique
// keys. A changed notice or header brings its new action handlers with it.
function listKey(node) {
  if (node.matches('.pin')) return 'pin';
  return node.dataset.key || node.classList[0] || node.tagName;
}

function patchList(parent, next) {
  const old = new Map(Array.from(parent.children, child => [listKey(child), child]));
  let before = parent.firstElementChild;
  for (const child of [...next.children]) {
    const key = listKey(child);
    const current = old.get(key);
    old.delete(key);
    if (!current) {
      parent.insertBefore(child, before);
      continue;
    }
    if (current !== before) parent.insertBefore(current, before);
    before = current.nextElementSibling;
    // The pointer's mark is the page's own, not a change to the button.
    if (current.classList.contains('pointed')) child.classList.add('pointed');
    if (current.isEqualNode(child)) continue;
    if (child.matches('section:not(.notice), header, .goal, .tasks, .work, .project-head, .project-bar, .project-place, .project-branch, .agent, .foot')) {
      if (child.matches('.foot, .work')) current.className = child.className;
      if (child.matches('.goal')) current.title = child.title;
      if (child.matches('.agent')) {
        if (child.hasAttribute('aria-expanded')) current.setAttribute('aria-expanded', child.getAttribute('aria-expanded'));
        current.title = child.title;
        current.setAttribute('aria-label', child.getAttribute('aria-label'));
        if (child.hasAttribute('aria-describedby')) current.setAttribute('aria-describedby', child.getAttribute('aria-describedby'));
        else current.removeAttribute('aria-describedby');
      }
      patchList(current, child);
    } else if (child.matches('.tokens')) copyTokens(current, child);
    else if (child.matches('.pin, .more, .group-toggle, .fold, .queue-total')) {
      if (child.matches('.group-toggle')) patchList(current, child);
      else current.replaceChildren(...child.childNodes);
      for (const name of ['aria-expanded', 'aria-pressed', 'aria-label', 'aria-description', 'title', 'disabled']) {
        if (child.hasAttribute(name)) current.setAttribute(name, child.getAttribute(name));
        else current.removeAttribute(name);
      }
    } else current.replaceWith(child);
  }
  for (const node of old.values()) node.remove();
}

function updateList(panel) {
  const previous = flyout.firstElementChild;
  flyout.hidden = !panel;
  if (!panel) {
    flyout.replaceChildren();
    resetDockList();
    return;
  }
  if (previous?.matches('.sheet') && panel.matches('.sheet')) {
    previous.className = panel.className;
    const focused = document.activeElement;
    patchList(previous, panel);
    if (previous.contains(focused) && focused !== document.activeElement) focused.focus({ preventScroll: true });
  } else {
    flyout.replaceChildren(panel, highlight);
    inspect(null);
  }
}

// The sheet grows out of the handle and folds back into it. Type keeps its size.
function sheetMotion(sheet, closing) {
  if (reduce.matches) return [];
  const left = document.body.dataset.dock === 'left';
  const direction = left ? -1 : 1;
  const h = Math.max(1, sheet.offsetHeight);
  const mid = Math.max(0, Math.min(1, .5 + (parseFloat(dockHandle.style.translate.split(' ')[1]) || 0) / h));
  // The aperture follows the handle even when the screen edge shifts the sheet.
  const shape = (width, height, radius, x) => {
    const top = Math.max(0, Math.min(1 - height, mid - height / 2));
    const side = 100 * (1 - width) + '%';
    return {
      clipPath: 'inset(' + (100 * top) + '% ' + (left ? side : '0%') + ' ' +
        (100 * (1 - top - height)) + '% ' + (left ? '0%' : side) + ' round ' + radius + 'px)',
      transform: 'translateX(' + direction * x + 'px)',
    };
  };
  const full = shape(1, 1, 17, 0);
  const seed = shape(.11, Math.min(.5, 58 / h), 24, 10);
  const frames = closing
    ? [full, { ...shape(.91, .85, 34, 3), offset: .36 }, seed]
    : [seed, { ...shape(.66, .5, 40, 4), offset: .31 },
      { ...shape(.994, .98, 23, -2), offset: .72 }, full];
  const timing = { duration: closing ? 235 : 390, fill: closing ? 'forwards' : 'backwards' };
  return [
    sheet.animate(frames, { ...timing, easing: closing ? 'cubic-bezier(.36,0,.68,1)' : 'cubic-bezier(.22,.62,.27,1)' }),
    sheet.animate(closing ? [{ opacity: 1 }, { opacity: 1, offset: .55 }, { opacity: 0 }]
      : [{ opacity: 0 }, { opacity: 1, offset: .28 }, { opacity: 1 }], timing),
    ...Array.from(sheet.querySelectorAll(':scope > .work, :scope > .project-head, :scope > .foot, :scope > .notice'),
      (node, i) => {
        const start = { opacity: 0, translate: direction * 9 + 'px 0' };
        const end = { opacity: 1, translate: '0px 0' };
        return node.animate(closing ? [end, start] : [start, end], {
          duration: closing ? 115 : 210, delay: closing ? 0 : 55 + Math.min(i, 6) * 13,
          easing: 'cubic-bezier(.18,.8,.24,1)', fill: timing.fill,
        });
      }),
  ];
}

const settledMotion = animations => Promise.all(animations.map(a => a.finished.catch(() => {})));

async function drawDock(view) {
  updateHandle(view);
  const sheet = flyout.querySelector(':scope > .sheet');
  if (sheet && !view.panel && dockFrame.isConnected) {
    inspect(null);
    const folding = sheetMotion(sheet, true);
    await settledMotion(folding);
    // Wanted again while folding: it stays, and does not open anew.
    if (pending?.panel) return folding.forEach(animation => animation.cancel());
  }
  const opening = flyout.hidden && view.panel?.matches('.sheet');
  updateList(view.panel);
  updateStack();
  if (!dockFrame.isConnected) content.replaceChildren(dockFrame);
  tracking ??= setInterval(trackPointer, pointerEvery);
  if (opening) flyout.firstElementChild.style.visibility = 'hidden';

  // Measure without the old window's viewport limit, then let CSS bound the
  // scroll area to the actual work area if native placement had to clamp it.
  const list = flyout.firstElementChild;
  const scroll = list?.scrollTop;
  dockFrame.classList.add('sizing');
  const width = dockFrame.offsetWidth;
  const height = dockFrame.offsetHeight;
  dockFrame.classList.remove('sizing');
  if (scroll) list.scrollTop = scroll;
  await resize(width, height);
  if (opening) list.style.visibility = '';
  const unfolding = opening ? sheetMotion(list, false) : [];
  // The highlight was measured on a sheet still on its way.
  if (unfolding.length) settledMotion(unfolding).then(() => inspect(inspectedRow()));
  if (pending !== undefined || !dock) return;
  if (focusAgent) {
    const row = [...flyout.querySelectorAll('.agent')].find(button => button.dataset.key === focusAgent);
    focusAgent = null;
    row?.focus({ preventScroll: true });
    row?.scrollIntoView({ block: 'nearest' });
  }
  inspect(inspectedRow());
}

// Events are observations of snapshots, independent of how long a bubble
// remains visible. A replay, a missing group or an inferred end isn't success.
const attempts = new Map();
const chats = new Map();
const adviceJobs = new Set();
let activityEvents = [];
let observed;
let expiry;
let fading;

function observeActivity({ card, now }, seed) {
  const silent = seed || !dock || card?.live_card === false
    || minimized || peek || pinned || confirmingOff || setup || offer || notices.length;
  const events = [];
  const activeJobs = new Set();
  const shown = new Set();
  const time = Date.parse(now);
  const since = observed;
  observed = time;
  for (const { item, closed } of entries.values()) {
    const { agents, chat } = item;
    const run = runKey(item);
    if (!closed) shown.add(run);
    const target = { run, id: item.id, kind: item.kind };
    for (const agent of agents) {
      const start = Date.parse(agent.started_at);
      const key = JSON.stringify([agent.id, agent.started_at]);
      const previous = attempts.get(key);
      const row = rowKey(item, agent);
      if (agent.state === 'running') {
        if (previous) continue;
        attempts.set(key, 'running');
        if (time >= start && time - start <= 30000) {
          const name = projectText(item, item.name) || folderName(item);
          events.push({ ...target, type: 'joined', key: 'join' + key, at: start, row,
            joins: [{ run, name, agent, solo: item.solo }] });
        }
      } else if (agent.state === 'done' && previous === 'running') {
        // Confirmation may arrive one snapshot after the inferred end.
        if (agent.confirmed !== true) continue;
        attempts.set(key, 'ended');
        const end = Date.parse(agent.finished_at);
        const at = finite(end) ? end : time;
        if (finite(start)) {
          events.push({ ...target, type: 'finished', key: 'finish' + key, at, row, agent,
            duration: dockDuration(Math.max(0, at - start)) });
        }
      } else attempts.set(key, 'ended');
    }

    if (chat) {
      const prior = chats.get(chat.run_id);
      const agent = agents.find(a => a.id === chat.from);
      const reply = agents.find(a => a.id === chat.replier);
      if (agent && (!prior || chat.messages > prior.messages || (prior.replier == null && reply))) {
        chats.set(chat.run_id, { messages: chat.messages, replier: chat.replier });
        const at = Date.parse(chat.last_at);
        // A merged group can fall back to an older run's chat, which is not news.
        if (at >= since) {
          events.push({ ...target, id: item.grouped ? chat.run_id : item.id, type: 'chat', key: 'chat' + chat.run_id, at,
            agent, reply, messages: chat.messages });
        }
      }
    }

    for (const job of item.advising || []) {
      const requester = agents.find(agent => agent.id === job.agent_id);
      if (!requester) continue;
      activeJobs.add(job.id);
      if (adviceJobs.has(job.id)) continue;
      adviceJobs.add(job.id);
      events.push({ ...target, type: 'advising', key: 'job' + job.id, at: Date.parse(job.started_at),
        agent: job, job: job.id, requester, row: rowKey(item, requester) });
    }
  }

  if (silent) return clearActivity();
  activityEvents = activityEvents.filter(event => event.joins
    ? event.joins.some(join => shown.has(join.run))
    : shown.has(event.run) && (event.type !== 'advising' || activeJobs.has(event.job)));
  const additions = events.filter(event => shown.has(event.run)).sort((a, b) => a.at - b.at);
  if (!additions.length) return;
  const held = heldBubble();
  const movable = entry => entry.button !== held && entry.button !== document.activeElement;
  const changed = new Set();
  for (const event of additions) {
    if (event.joins && event.kind === 'swarm') {
      // Include neighbouring snapshots, but never change a target under the pointer.
      const recent = activityEvents.filter(entry => entry.joins && entry.kind === 'swarm'
        && movable(entry) && Math.abs(event.at - entry.at) <= 2000);
      if (recent.some(entry => entry.joins.length > 1 || entry.run !== event.run)) {
        // Grow one bubble in place so the entrance animation only plays once.
        const batch = recent.shift();
        for (const entry of recent) batch.joins.push(...entry.joins);
        batch.joins.push(...event.joins);
        activityEvents = activityEvents.filter(entry => !recent.includes(entry));
        changed.add(batch);
        continue;
      }
    }
    const existing = activityEvents.find(entry => entry.key === event.key);
    if (existing) Object.assign(existing, event);
    else activityEvents.push(event);
    changed.add(existing || event);
  }
  activityEvents.sort((a, b) => a.at - b.at);
  while (activityEvents.length > 3) activityEvents.splice(activityEvents.findIndex(movable), 1);
  // The cap may have dropped some again. Only what is shown is announced.
  const shownNow = activityEvents.filter(event => changed.has(event));
  if (!shownNow.length) return;
  for (const event of shownNow) {
    event.button ??= action('dock-bubble ' + event.type, () => selectActivity(event));
    renderBubble(event.button, event);
  }
  news.textContent = shownNow.map(entry => entry.button.getAttribute('aria-label')).join('. ');
  scheduleExpiry(4800);
}

function selectActivity(event) {
  if (event.type === 'chat') {
    clearActivity();
    refresh();
    return invoke('live_open', { id: event.id, kind: event.kind });
  }
  focusAgent = event.joins?.length > 1 ? null : event.row;
  previewDock();
}

function eventSymbol(type) {
  if (type === 'joined' || type === 'finished') return icon(type === 'joined' ? 'add' : 'check');
  const symbol = svg('svg', { class: 'glyph', viewBox: '0 0 16 16', 'aria-hidden': true });
  const d = type === 'advising'
    ? 'M6 11.5c0-2-2.5-2.5-2.5-6a4.5 4.5 0 0 1 9 0c0 3.5-2.5 4-2.5 6ZM6.8 14.2h2.4'
    : 'M3 2.5h10A1.5 1.5 0 0 1 14.5 4v6a1.5 1.5 0 0 1-1.5 1.5H7L2 14V4a1.5 1.5 0 0 1 1-1.5ZM5 6h6M5 8.5h4';
  symbol.append(svg('path', { d }));
  return symbol;
}

function renderJoin(button, kind, joins) {
  const { agent, name } = joins[0];
  const line = el('span', 'join-line');
  let title = name;
  let logo;
  if (joins.length > 1) {
    const agents = joins.map(join => join.agent);
    const swarms = new Set(joins.map(join => join.run)).size;
    logo = agentPile(agents);
    title = agents.map(modelName).join(', ');
    line.append(el('strong', '', agents.length + ' agents'),
      joins.some(join => join.solo) ? ' started' : ' joined ' + swarms + ' swarms');
  } else {
    logo = group('event-logo', providerLogo(agent.provider, true), eventSymbol('joined'));
    line.append(el('strong', '', modelName(agent)));
    if (agent.effort) line.append(' ', el('em', '', label(agent.effort)));
    line.append(joins[0].solo ? ' started' : ' joined the ' + kind);
  }
  const text = group('event-label join-text', el('span', 'swarm-name', title), line);
  button.replaceChildren(logo, text, icon('next'));
  button.setAttribute('aria-label', title + '. ' + line.textContent);
}

function renderBubble(button, { type, kind, joins, agent, requester, reply, messages, duration }) {
  if (joins) return renderJoin(button, kind, joins);
  const logo = group('event-logo', providerLogo(agent.provider, true));
  const text = el('span', 'event-label');
  const model = agent => el('strong', '', modelName(agent));
  text.append(model(agent));
  button.replaceChildren(logo, text);
  if (type === 'chat') {
    if (reply) {
      logo.classList.add('pair');
      logo.append(group('second-logo', providerLogo(reply.provider, true)));
      text.append(' and ', model(reply), ' are chatting');
      button.append(group('messages', eventSymbol(type), String(messages)));
    } else text.append(' started a group chat');
  } else {
    logo.append(eventSymbol(type));
    if (type === 'advising') text.append(' is advising ', model(requester));
    else text.append(' finished in ' + duration);
  }
  button.setAttribute('aria-label', text.textContent + (reply ? ', ' + messages + ' messages' : ''));
}

function clearActivity() {
  cancelExpiry();
  activityEvents = [];
  news.textContent = '';
}

function heldBubble() {
  return hovered(stack, '.dock-bubble') || stack.querySelector('.dock-bubble:focus');
}

function updateStack() {
  const held = heldBubble();
  const index = activityEvents.findIndex(entry => entry.button === held);
  // Positions are relative to the window centre. Growing around the held
  // button instead of re-centring the stack keeps the hit target still.
  const top = index < 0 ? -(activityEvents.length - 1) * 24 : parseFloat(held.style.top) - index * 48;
  for (const button of [...stack.children]) {
    if (!activityEvents.some(entry => entry.button === button)) button.remove();
  }
  stack.hidden = !activityEvents.length;
  if (stack.hidden) {
    news.textContent = '';
    return;
  }
  let entering = 0;
  activityEvents.forEach(({ button }, i) => {
    button.style.top = top + i * 48 + 'px';
    if (button.parentNode === stack) return;
    button.style.setProperty('--arrival', entering++ * 65 + 'ms');
    stack.insertBefore(button, stack.children[i] || null);
  });
  const bottom = top + (activityEvents.length - 1) * 48;
  stack.style.setProperty('--extent', Math.max(-top, bottom) + 20 + 'px');
  if (held && index < 0) scheduleExpiry(3000);
}

function cancelExpiry() {
  clearTimeout(expiry);
  fading?.cancel();
  fading = null;
}

function scheduleExpiry(delay) {
  cancelExpiry();
  if (!activityEvents.length || heldBubble()) return;
  expiry = setTimeout(async () => {
    const first = activityEvents[0];
    if (!first || heldBubble()) return;
    if (!reduce.matches) {
      const toward = document.body.dataset.dock === 'left' ? -1 : 1;
      fading = first.button.animate([
        { opacity: 1, transform: 'none' },
        { opacity: 0, transform: 'translateX(' + 12 * toward + 'px) scale(.96)' },
      ], { duration: 190, easing: 'cubic-bezier(.45,0,.8,.55)', fill: 'forwards' });
      try { await fading.finished; } catch { return; }
      fading = null;
    }
    if (first === activityEvents[0]) activityEvents.shift();
    refresh();
    scheduleExpiry(650 - (reduce.matches ? 0 : 190));
  }, delay);
}

stack.addEventListener('pointerenter', cancelExpiry);
stack.addEventListener('focusin', cancelExpiry);
stack.addEventListener('pointerleave', () => scheduleExpiry(3000));
stack.addEventListener('focusout', () => queueMicrotask(() => scheduleExpiry(3000)));
