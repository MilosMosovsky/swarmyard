'use strict';

// The tray owns history edits. Keep list navigation here so a new reading can
// rebuild the rows without losing the selection, filter, or scroll position.
let activity = null;
const activityTabs = ['Tools', 'Models', 'Tasks'];

function activityPeriod(usage) {
  return 'Last ' + configCount(usage.days || 7, 'day');
}

function activityPreview(usage) {
  const open = button('activity', 'link', 'Activity', () => {
    activity = { top: main.scrollTop, tab: 'Tools' };
    render('title', 0);
  });
  open.prepend(icon('pulse'));
  open.title = usage.error ? 'Records unavailable' : usage.enabled === false ? 'Recording off' : activityPeriod(usage);
  return open;
}

function activityBack() {
  if (activity.history) {
    delete activity.history;
    delete activity.issue;
    if (messageView === 'pace') message = '';
    render('activity-history', 0);
  } else if (activity.detail !== undefined) {
    const { parent } = activity;
    Object.assign(activity, parent);
    delete activity.parent;
    delete activity.detail;
    render(parent.focus, 0);
  } else if (activity.search) {
    activity.search = false;
    activity.query = '';
    render('activity-search', 0);
  } else {
    const { top } = activity;
    activity = null;
    if (messageView === 'pace') message = '';
    render('activity', top);
  }
}

function activitySearch() {
  if (activity.detail !== undefined || activity.history || saving) return;
  activity.search = true;
  render('activity-query', 0);
  $('.activity-query')?.select();
}

// Keys are stable across renames and reordering. Never identify a model by its display name.
function activityGroups(picks, byModel) {
  const groups = new Map();
  for (const { provider, model, kind, count } of picks) {
    const modelRow = { id: JSON.stringify([provider, model]), provider,
      name: findModel(snapshot.config, model)?.name || words(model) };
    const task = { id: kind, name: taskName(kind) };
    const [group, item] = byModel ? [modelRow, task] : [task, modelRow];
    if (!groups.has(group.id)) groups.set(group.id, { ...group, count: 0, items: [] });
    const row = groups.get(group.id);
    row.count += count;
    row.items.push({ ...item, count });
  }
  return [...groups.values()];
}

function activityRate(ratio) {
  if (ratio > 0 && ratio < .0005) return '<0.1%';
  if (ratio < 1 && ratio > .9995) return '>99.9%';
  return (ratio * 100).toFixed(1) + '%';
}

function activitySummary(usage, models, tasks, detail) {
  const summary = group('activity-summary');
  const period = activityPeriod(usage);
  const title = (name, subtitle) => group('activity-total', el('strong', '', name), el('p', '', subtitle));
  if (detail) {
    if (detail.provider) summary.append(providerLogo(detail.provider));
    summary.append(title(detail.name, detail.unknown ? 'No model selected' :
      configCount(detail.count, 'selection') + ' in the ' + period.toLowerCase()));
  } else if (activity.tab !== 'Tools') {
    const count = models.reduce((total, model) => total + model.count, 0);
    summary.append(title(count.toLocaleString('en') + (count === 1 ? ' selection' : ' selections'), period),
      group('activity-metric', el('strong', '', configCount(models.length, 'model')), configCount(tasks.length, 'task type')));
  } else {
    const calls = usage.calls ?? (usage.tools || []).filter(Boolean).reduce((sum, item) => sum + item.calls, 0);
    const failed = usage.failed || 0;
    const ratio = calls ? failed / calls : 0;
    const ring = group('activity-ring', icon('pulse'));
    ring.style.setProperty('--failed', (100 * ratio) + '%');
    const metric = group('activity-metric');
    if (calls) metric.append(el('strong', '', activityRate(1 - ratio) + ' succeeded'));
    if (failed) {
      const filter = button('activity-failed', '', failed.toLocaleString('en') + ' failed', () => {
        activity.failures = !activity.failures;
        activity.sort = null;
        activity.scroll = 0;
        render('activity-failed');
      });
      filter.title = activity.failures ? 'Show all tools' : 'Only tools with failures';
      filter.setAttribute('aria-pressed', !!activity.failures);
      metric.append(filter);
    } else metric.append('No failures');
    summary.append(ring, title(calls.toLocaleString('en') + (calls === 1 ? ' call' : ' calls'), period), metric);
  }
  return summary;
}

function activitySwitch() {
  const tabs = group('activity-tabs');
  tabs.setAttribute('role', 'group');
  tabs.setAttribute('aria-label', 'Group activity by');
  const selected = activityTabs.indexOf(activity.tab);
  const thumb = el('span', 'activity-selected');
  thumb.style.transform = 'translateX(' + selected * 100 + '%)';
  tabs.append(thumb);
  activityTabs.forEach((name, index) => {
    const key = 'activity-' + name;
    const tab = button(key, '', name, () => {
      if (name === activity.tab) return;
      activity = { top: activity.top, tab: name };
      render(key, 0);
      const target = $('.activity-selected');
      if (!target) return;
      motion(target, { transform: thumb.style.transform }, { transform: target.style.transform }, 215);
      motion($('.activity-results'), { opacity: .5, transform: 'translateX(' + (index > selected ? 6 : -6) + 'px)' },
        { opacity: 1, transform: 'none' }, 155);
    });
    tab.setAttribute('aria-pressed', name === activity.tab);
    tabs.append(tab);
  });
  tabs.addEventListener('keydown', event => {
    if (!['ArrowLeft', 'ArrowRight'].includes(event.key)) return;
    event.preventDefault();
    const buttons = tabs.querySelectorAll('button');
    const next = selected + (event.key === 'ArrowLeft' ? -1 : 1);
    buttons[(next + buttons.length) % buttons.length].click();
  });
  return tabs;
}

function activityDrill(row, key) {
  const { query, search, scroll, sort } = activity;
  activity.parent = { query, search, scroll, sort, focus: key };
  Object.assign(activity, { detail: row.id, query: '', search: false, scroll: 0, sort: null });
  render('title', 0);
  const results = $('.activity-results');
  if (results) motion(results, { opacity: .5, transform: 'translateX(7px)' }, { opacity: 1, transform: 'none' }, 160);
}

function activityRows(results, items, detail) {
  const tools = activity.tab === 'Tools';
  const byModel = activity.tab === 'Models';
  const query = activity.query?.trim().toLowerCase();
  const total = tools ? 0 : items.reduce((sum, row) => sum + row.count, 0);
  const rows = items.filter(row => (!activity.failures || row.failed)
    && (!query || [row.name, row.tool, row.provider].some(text => text?.toLowerCase().includes(query))));
  const { key, direction } = activity.sort || { key: tools ? 'failed' : 'count', direction: -1 };
  rows.sort((a, b) => direction * (key === 'name' ? a.name.localeCompare(b.name) : a[key] - b[key])
    || (tools ? b.calls - a.calls : b.count - a.count) || a.name.localeCompare(b.name));

  const column = (field, name) => {
    const id = 'activity-sort-' + field;
    const header = button(id, '', name, () => {
      activity.sort = { key: field, direction: key === field ? -direction : field === 'name' ? 1 : -1 };
      activity.scroll = 0;
      render(id);
    });
    const label = field === 'rate' ? 'Failure rate' : name;
    header.title = 'Sort by ' + label;
    header.setAttribute('aria-label', header.title + (field === key ? direction < 0 ? ', descending' : ', ascending' : ''));
    if (field === key) header.prepend(icon(direction < 0 ? 'down' : 'up'));
    return header;
  };
  const kind = tools ? 'Tool' : detail?.unknown ? 'Unknown task' : byModel !== !!detail ? 'Model' : 'Task';
  const heading = group('activity-columns activity-line',
    column('name', kind + (tools || detail || query ? ' (' + rows.length + ')' : '')));
  if (tools) heading.append(column('calls', 'Calls'), column('failed', 'Failed'), column('rate', 'Fail %'));
  else heading.append(el('span', '', 'Share'), column('count', detail?.unknown ? 'Calls' : 'Picks'));
  const list = group('activity-list');
  list.tabIndex = 0;
  list.dataset.key = 'activity-list';
  list.setAttribute('role', 'region');
  list.setAttribute('aria-label', kind + ' breakdown');
  for (const row of rows) {
    const key = 'activity-open-' + row.id;
    const line = row.items ? button(key, 'activity-line', '', () => activityDrill(row, key)) : group('activity-line');
    const name = el('span', 'activity-name');
    name.title = row.tool || row.name;
    if (row.provider) {
      const logo = providerLogo(row.provider);
      logo.alt = label(row.provider);
      name.append(logo);
    }
    name.append(el('span', '', row.name));
    line.append(name);
    if (tools) {
      line.append(el('span', '', row.calls.toLocaleString('en')),
        el('span', row.failed ? 'activity-danger' : 'activity-muted', row.failed),
        el('span', 'activity-muted', row.failed ? activityRate(row.rate) : '0%'));
    } else {
      const share = total ? row.count / total : 0;
      const bar = el('span', 'activity-share');
      bar.style.setProperty('--share', (share * 100) + '%');
      bar.title = activityRate(share);
      bar.setAttribute('role', 'img');
      bar.setAttribute('aria-label', bar.title);
      line.append(bar, el('span', '', row.count.toLocaleString('en')));
      if (row.items) line.append(icon('next'));
    }
    list.append(line);
  }
  if (!rows.length) {
    const empty = el('p', 'empty', query || activity.failures ? 'No matches.' : 'No activity in this period.');
    if (query || activity.failures) empty.append(button('activity-clear', 'link', 'Clear filters', () => {
      activity.query = '';
      activity.failures = false;
      render(activity.search ? 'activity-query' : 'title');
    }));
    list.append(empty);
  }
  results.replaceChildren(heading, list);
  list.scrollTop = activity.scroll || 0;
  const state = activity;
  list.addEventListener('scroll', () => { if (list.isConnected) state.scroll = list.scrollTop; });
}

function renderActivity(usage) {
  if (activity.history) return renderHistory(usage);
  const picks = (usage.picks || []).filter(Boolean);
  const models = activityGroups(picks, true);
  const tasks = activityGroups(picks, false);
  const unknown = (usage.unknown_kinds || []).filter(Boolean);
  const tools = activity.tab === 'Tools';
  const names = { agent_pick: 'Model selection', advise: 'Second opinions' };
  const rows = tools ? (usage.tools || []).filter(Boolean).map(row => ({
    ...row, name: Object.hasOwn(names, row.tool) ? names[row.tool] : label(row.tool),
    failed: row.failed || 0, rate: row.calls ? (row.failed || 0) / row.calls : 0,
  })) : activity.tab === 'Models' ? models : tasks;
  const missing = { id: null, unknown: true, name: 'Unknown tasks',
    items: unknown.map(row => ({ name: row.kind, count: row.calls })) };
  const detail = activity.detail === null ? missing : rows.find(row => row.items && row.id === activity.detail);
  if (activity.detail !== undefined && (!detail || !detail.items.length)) {
    Object.assign(activity, activity.parent);
    delete activity.parent;
    delete activity.detail;
    return renderActivity(usage);
  }
  if (!usage.failed) activity.failures = false;
  const head = subhead(detail ? activity.tab : 'Activity', detail ? 'Activity' : 'Usage', activityBack);
  const page = group('activity-page', head);
  const results = group('activity-results');
  results.classList.toggle('activity-tools', tools);
  content.append(page);
  if (activity.search) {
    const input = el('input', 'activity-query');
    input.type = 'search';
    input.dataset.key = 'activity-query';
    input.placeholder = 'Search ' + activity.tab.toLowerCase();
    input.setAttribute('aria-label', input.placeholder);
    input.value = activity.query || '';
    input.addEventListener('input', () => {
      activity.query = input.value;
      activity.scroll = 0;
      activityRows(results, rows);
    });
    head.replaceChildren(input, button('activity-cancel', 'link', 'Cancel', activityBack));
  } else if (!detail) {
    const search = button('activity-search', '', '', activitySearch);
    search.setAttribute('aria-label', 'Search activity');
    search.title = 'Search activity (⌘F)';
    search.append(icon('search'));
    head.append(search);
  }
  if (usage.error) page.append(el('p', 'alert', usage.error));
  else {
    page.append(activitySummary(usage, models, tasks, detail));
    if (!detail) page.append(activitySwitch());
    if (!detail && activity.tab === 'Tasks' && unknown.length) {
      const key = 'activity-unknown';
      const link = button(key, 'link', configCount(unknown.length, 'unknown task type'), () => activityDrill(missing, key));
      link.append(icon('next'));
      page.append(link);
    }
    page.append(results);
  }
  const history = button('activity-history', 'activity-history', 'Local history', () => {
    activity.history = true;
    render('title', 0);
  });
  history.prepend(icon('reset'));
  history.append(el('span', '', usage.enabled === false ? 'Logging off' : sizeText(usage.db_bytes || 0)), icon('next'));
  page.append(group('activity-footer', history));
  if (!usage.error) activityRows(results, detail?.items || rows, detail);
}
