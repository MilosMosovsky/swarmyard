'use strict';

const dockRuns = runDisclosures();
let detailedAgent;
let queueFirst = false;

function projectStats(item) {
  const working = count(item.agents, 'running');
  const done = count(item.agents, 'done');
  const failed = count(item.agents, 'failed');
  const total = Math.max(item.planned || 0, item.agents.length);
  const waiting = Math.max(0, total - working - done - failed);
  const queued = item.state === 'running' ? Math.min(waiting, item.queued || 0) : 0;
  const phase = item.state !== 'running' ? item.state : failed ? 'failed' : working ? 'running'
    : item.checking ? 'checking' : queued ? 'queued' : waiting ? 'waiting' : 'starting';
  const rank = { running: 0, failed: 1, checking: 2, queued: 3, starting: 4, waiting: 5, paused: 6 };
  return { item, working, done, failed, waiting, queued, total, phase, rank: rank[phase] ?? 6 };
}

function projectStatus(stats) {
  const { item, phase, working, failed, waiting, queued, done, total } = stats;
  const [symbol, text] = {
    running: ['run', working + ' working'],
    failed: ['you', failed ? failed + ' failed' : 'Failed'],
    queued: ['wait', queued + ' queued'],
    waiting: ['wait', waiting + ' waiting'],
    paused: ['pause', 'Paused'],
    checking: ['wait', 'Checking'],
    starting: ['wait', item.agents.length ? 'Finishing' : 'Starting'],
    stopped: ['stop', 'Stopped'],
    done: ['check', 'Done'],
  }[phase];
  const mark = phase === 'running' ? agentPile(item.agents.filter(a => a.state === 'running').slice(0, 3))
    : stepMark(phase, symbol);
  const state = group('project-phase ' + phase, mark, text);
  const statsLine = group('project-stats', state);
  if (phase === 'done') return statsLine;
  if (queued && phase !== 'queued') statsLine.append(group('project-progress queued', icon('wait'), queued + ' queued'));
  else if (failed && working) statsLine.append(el('span', 'project-progress', working + ' working'));
  else if (done) statsLine.append(el('span', 'project-progress done', done + ' of ' + total + ' done'));
  else if (working && waiting) statsLine.append(el('span', 'project-progress', waiting + ' waiting'));
  return statsLine;
}

function projectRow(stats, folded) {
  const { item, done } = stats;
  const key = runKey(item);
  const folder = folderName(item);
  const title = projectText(item, item.name) || folder;
  const row = group('work');
  row.dataset.key = key;
  row.classList.toggle('deemphasized', queueFirst && !stats.queued && !stats.failed);
  const target = item.agents.find(a => rowKey(item, a) === focusAgent);
  if (target) {
    dockRuns.set(key, true);
    if (target.state === 'done') dockRuns.showDone(key, true);
  }
  const expanded = !folded && dockRuns.open(key, isOpen(item));
  const toggle = action('group-toggle', event => {
    dockRuns.set(key, event.currentTarget.getAttribute('aria-expanded') !== 'true');
    refresh();
  });
  toggle.setAttribute('aria-expanded', String(expanded));
  const place = title !== folder ? folder : '';
  toggle.title = [title, place].filter(Boolean).join(' — ');
  toggle.append(icon('next'), el('strong', 'project-title', title));
  const tokens = tokensUsed(item);
  if (place || tokens.length) {
    toggle.append(group('project-place', ...(place ? [el('span', 'project-folder', place)] : []), ...tokens));
  }
  // Once open, the child rows own working, waiting and completed status.
  if (!expanded || ['stopped', 'paused', 'checking', 'starting'].includes(stats.phase)
      || (stats.phase === 'failed' && !stats.failed)) toggle.append(projectStatus(stats));
  row.append(toggle);
  if (!expanded) return row;

  const branch = group('project-branch');
  const states = ['running', 'failed', 'waiting'];
  const appendAgent = agent => {
    const id = rowKey(item, agent);
    const task = agentRow(item, agent, () => {
      detailedAgent = detailedAgent === id ? null : id;
      refresh();
    });
    task.setAttribute('aria-expanded', String(detailedAgent === id));
    branch.append(task);
  };
  for (const state of states) item.agents.filter(agent => agent.state === state).forEach(appendAgent);
  function pendingRow(key, count, label) {
    const row = group('empty-run ' + key, icon('wait'), count + (count === 1 ? ' step ' : ' steps ') + label);
    row.dataset.key = key;
    branch.append(row);
  }
  if (stats.queued) pendingRow('queued', stats.queued, 'queued for a slot');
  const waiting = stats.waiting - stats.queued;
  if (waiting && item.state === 'running') pendingRow('waiting', waiting, 'waiting');
  if (done) {
    const agents = item.agents.filter(a => a.state === 'done');
    const fold = action('fold', () => {
      dockRuns.showDone(key, !dockRuns.doneOpen(key));
      refresh();
    });
    fold.setAttribute('aria-expanded', String(dockRuns.doneOpen(key)));
    if (!dockRuns.doneOpen(key)) fold.append(agentPile(agents));
    fold.append(el('span', 'done', 'Done (' + done + ')'), icon('next'));
    branch.append(fold);
    if (dockRuns.doneOpen(key)) agents.forEach(appendAgent);
  }
  const chosen = item.agents.find(agent => rowKey(item, agent) === detailedAgent);
  const open = choice('view-run', item.grouped && !chosen ? 'View all' : 'View run', () => openRun(item, chosen));
  // A changed target brings its own handler with it.
  open.dataset.run = chosen?.run_id ?? item.id;
  open.append(icon('ahead'));
  const close = closeAction(() => {
    for (const entry of entries.values()) if (runKey(entry.item) === key) entry.closed = true;
    refresh();
  }, 'Close ' + [title, place].filter(Boolean).join(' in '));
  close.title = item.grouped ? 'Hide this job' : 'Hide this run';
  close.replaceChildren('Hide');
  branch.append(group('project-actions', open, close));
  row.append(branch);
  return row;
}

// Agents that a session started one by one are no swarm, also when they share a job.
// One that is only starting has no agent yet and still counts.
const soloCount = item => Math.max(1, projectStats(item).total);

function openCount(active) {
  const parts = [];
  const add = (number, name) => number && parts.push(number + ' ' + name + (number === 1 ? '' : 's'));
  const others = active.filter(item => !item.solo);
  add(others.length, others.every(item => item.kind === 'swarm') ? 'swarm' : 'run');
  add(active.filter(item => item.solo).reduce((sum, item) => sum + soloCount(item), 0), 'agent');
  return parts.join(', ') || 'Recent';
}

function projectSheet(visible, folded, ...before) {
  const stats = visible.map(({ item }) => projectStats(item)).sort((a, b) => a.rank - b.rank);
  const items = stats.map(s => s.item);
  const active = items.filter(isOpen);
  dockRuns.sync(active.map(runKey), items.map(runKey));
  const working = runningCount(items);
  const bar = group('project-bar', el('span', 'mark'), el('strong', '', openCount(active)));
  const { queued, limit } = capacity;
  const hasSlots = limit && items.some(i => i.kind === 'swarm');
  const hasQueue = stats.some(s => s.queued);
  if (!hasQueue) queueFirst = false;
  if (hasSlots) {
    bar.append(el('span', 'project-total', slotSummary(capacity.working, limit)));
  } else if (working && !active.every(item => item.solo && projectStats(item).working === soloCount(item))) {
    bar.append(el('span', 'project-total', working + (working === 1 ? ' agent working' : ' agents working')));
  }
  if (queued) {
    const filter = action('queue-total', () => {
      queueFirst = !queueFirst;
      refresh();
      flyout.querySelector('.sheet')?.scrollTo(0, 0);
    });
    filter.title = queueFirst ? 'Restore working ones first' : 'Show queued ones first';
    filter.setAttribute('aria-label', queued + ' steps queued. ' + filter.title);
    filter.setAttribute('aria-description', queueNote(capacity.working, limit));
    filter.setAttribute('aria-pressed', String(queueFirst));
    filter.append(icon('wait'), queued + ' queued', icon(queueFirst ? 'cross' : 'next'));
    filter.disabled = !hasQueue;
    bar.append(filter);
  }
  const minimizeAll = action('minimize', minimize);
  minimizeAll.setAttribute('aria-label', 'Minimize all');
  minimizeAll.title = 'Minimize all';
  minimizeAll.append(icon('remove'));
  bar.append(minimizeAll);
  const head = group('project-head', bar);
  if (hasSlots) head.append(slotMeter(capacity.working, limit));
  if (queued && hasSlots && capacity.working < limit) {
    head.append(el('p', 'queue-note', queueNote(capacity.working, limit)));
  }
  // Keep the panel height and the queue button fixed under the pointer.
  const shown = queueFirst ? stats.sort((a, b) => b.queued - a.queued) : stats;
  const panel = group('face sheet project-sheet', ...before, head, ...shown.map(s => projectRow(s, folded)));
  panel.classList.toggle('compact', dockRuns.compact);
  if (!folded) panel.append(footer(null));
  return panel;
}
