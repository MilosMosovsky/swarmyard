'use strict';

// The Stats tab. popup.js draws it through renderStats() and lends it the shared
// parts. A report is read when the tab opens and once a minute, never with a snapshot.

const statsPeriods = [['hour', 'Hour'], ['day', 'Day'], ['week', '7 days'], ['month', '30 days']];
const statsPage = {
  period: 'day',
  provider: null, // limits the runs
  report: null,
  asked: null, // the period and provider that the report answers
  pages: 1, // of runs, in the report
  asking: 0, // for so many pages, while a read is under way
  open: null, // the run whose details show
  cursors: {}, // the bucket that the keyboard chose in each graph
  loading: false,
  error: '',
  turn: 0, // of the newest request: an older answer is dropped
  version: 0,
  drawn: 0,
};

const statsOutdated = () => statsPage.version !== statsPage.drawn;
const statsChoice = () => ({ period: statsPage.period, provider: statsPage.provider });

function resetStats() {
  Object.assign(statsPage, { provider: null, pages: 1, asking: 0, open: null, cursors: {}, loading: false, turn: statsPage.turn + 1 });
  delete statsPage.issue;
}

// Reads the open pages of runs again too, because their runs go on. All come in one
// answer, so none is there twice or missing. A read that overtakes another one asks
// for its pages. `failed` can show an error where the user asked.
async function loadStats({ pages = statsPage.asking || statsPage.pages, failed } = {}) {
  const turn = ++statsPage.turn;
  const choice = statsChoice();
  const stale = () => turn !== statsPage.turn;
  Object.assign(statsPage, { loading: true, asking: pages });
  try {
    const read = () => bridge.core.invoke('stats_report', { ...choice, pages });
    const hasOpen = () => report.work?.page.runs.some(run => run.id === statsPage.open);
    let report = await read();
    // Newer runs can push the opened one to the next page.
    if (!stale() && statsPage.open !== null && !hasOpen() && report.work?.page.more) {
      pages++;
      report = await read();
    }
    if (stale()) return;
    Object.assign(statsPage, { report, pages, asked: choice, error: '' });
    // It can also be older than the period by now.
    if (!hasOpen()) statsPage.open = null;
  } catch (error) {
    if (stale()) return;
    // What another period showed must not stand under this one.
    if (JSON.stringify(statsPage.asked) !== JSON.stringify(choice)) statsPage.report = null;
    if (failed && statsPage.report) failed(String(error));
    else statsPage.error = String(error);
  }
  Object.assign(statsPage, { loading: false, asking: 0 });
  statsPage.version++;
  if (view === 'stats') catchUp();
}

function changeStats(change) {
  Object.assign(statsPage, { pages: 1, asking: 0, open: null, cursors: {} }, change);
  delete statsPage.issue;
  loadStats();
  render();
}

async function compareStatsWith(model) {
  delete statsPage.issue;
  try {
    await bridge.core.invoke('stats_compare_with', { model });
  } catch (error) {
    if (view === 'stats') rejectHere(String(error), 'stats-model');
    return;
  }
  loadStats();
}

async function showEarlierRuns() {
  const last = statsPage.report.work.page.runs.at(-1).id;
  delete statsPage.issue;
  await loadStats({
    pages: statsPage.pages + 1,
    failed: message => { statsPage.issue = { key: 'stats-earlier', message }; },
  });
  // Without more to show, the button is gone. Go on where it was.
  const { page } = statsPage.report?.work || {};
  const before = page ? page.runs.findIndex(run => run.id === last) : -1;
  // The runs from there on can be older than the period by now.
  const next = (before >= 0 && page.runs[before + 1]) || page?.runs.at(-1);
  if (view === 'stats' && next && !page.more && document.activeElement === main) {
    controlFor('stats-run-' + next.id)?.focus({ preventScroll: true });
  }
}

function closeStatsRun() {
  const { open } = statsPage;
  if (open === null) return false;
  statsPage.open = null;
  render('stats-run-' + open);
  return true;
}

// A run can leave the period while it has the focus. showEarlierRuns() moves its own.
function statsHeir(key) {
  return key.startsWith('stats-run-') ? 'stats-provider' : key === 'stats-earlier' ? '' : 'stats-' + statsPage.period;
}

// --- Why a run went to its provider. The words are those of src/pace/why.rs.

const statsScopes = {
  any: () => '',
  cheapest: () => 'A light model was asked for',
  provider: run => label(run.provider) + ' was asked for',
  model: run => run.model + ' was asked for',
  other_company: () => 'A second opinion from another company',
  other_model: () => 'A second opinion from another model',
  same_company: () => 'No other company could give a second opinion',
  unknown: () => '',
};
const statsCauses = {
  unrecorded: () => 'The reason was not recorded',
  priority: run => 'You gave ' + label(run.provider) + ' priority',
  first_choice: () => 'Your first choice for this work',
  only_option: () => 'No other model could take it',
  next_choice: () => 'Your first choices could not take it',
  most_unused: run => label(run.provider) + ' had the most unused quota',
  rotation: () => 'Its turn among equal models',
  chooser: () => 'Pacer AI picked it from equal models',
  all_ahead_of_pace: () => 'All were ahead of pace, this one had the most quota left for its time',
  usage_unknown: () => 'Usage unknown, so the first in line ran',
  unknown: () => 'A newer version of Swarmyard chose it',
};
const statsReasons = {
  not_in_settings: name => name + ' is not in your settings',
  not_installed: name => name + ' was not installed',
  switched_off: name => name + ' was switched off',
  cannot_edit: name => name + ' can’t edit files',
  no_workers: name => name + ' does not run agents here',
  no_model_for_step: name => name + ' has no model for this work',
  unavailable: name => name + ' was not available',
  sign_in_unconfirmed: name => name + '’s sign-in could not be confirmed',
  usage_unread: name => name + '’s usage could not be read',
  at_limit: name => name + ' was at its limit',
  only_reserve_left: name => name + ' had only your reserve left',
  five_hour_window: (name, { limit }) => name + ' had its 5-hour window at ' + percent.format(limit) + '% or more',
  ahead_of_pace: (name, { points }) => name + ' was ' + statsShare(points) + ' ahead of pace',
  swarm_share_used: (name, { share }) => name + ' had used the swarm’s weekly share of ' + statsShare(share),
  step_above_share: (name, { share }) => name + ' would need more than the swarm’s weekly share of ' + statsShare(share),
  use_rose_too_much: (name, { points }) => name + '’s usage rose by ' + statsShare(points) + ', more than the swarm explains',
  not_prioritized: name => name + ' did not have priority',
  lower_choice: name => name + ' comes later in your settings',
  less_unused: name => name + ' had less unused quota',
  not_its_turn: name => name + ' was equal, but not next in turn',
  chooser_picked_other: name => name + ' was equal, but Pacer AI picked another',
  found_it: name => name + ' found what this run checks',
  failed_before: name => name + ' failed the try before',
  used_last_time: name => name + ' had the previous try',
  did_not_start: name => name + ' did not start',
  askers_company: name => name + ' is from the company of the model that asked',
  askers_model: name => name + ' has only the model that asked',
  no_advisor: name => name + ' is off as an advisor',
  cannot_advise: name => name + ' can’t give second opinions here',
  unknown: name => name + ' was left out by a newer version of Swarmyard',
};
// What kept a provider from the work at that time, unlike a setting or a comparison.
const statsBlocked = ['at_limit', 'only_reserve_left', 'five_hour_window', 'ahead_of_pace', 'swarm_share_used',
  'step_above_share', 'use_rose_too_much', 'unavailable', 'sign_in_unconfirmed', 'usage_unread'];

function statsShare(share) {
  return share > 0 && share < 1 ? 'less than 1%' : percent.format(share) + '%';
}

function statsSentence(table, word, ...facts) {
  return (Object.hasOwn(table, word) ? table[word] : table.unknown)(...facts);
}

function passedOver({ provider, reason }) {
  const until = Date.parse(reason.until);
  return statsSentence(statsReasons, reason.is, label(provider), reason)
    + (finite(until) ? ' until ' + calendarTime(until) : '');
}

// The one fact that explains the provider best.
function shortReason(run) {
  const { scope, cause, passed_over: passed = [] } = run.why;
  const lost = (...words) => passed.find(p => words.includes(p.reason.is));
  const because = ({ provider, reason }) => statsSentence(statsReasons, reason.is, label(provider), reason);
  const asked = statsSentence(statsScopes, scope, run);
  if (['provider', 'model'].includes(scope)) return asked;
  const finder = lost('found_it');
  if (finder) return 'Checks ' + label(finder.provider) + '’s findings';
  if (['other_company', 'other_model', 'same_company'].includes(scope)) return asked;
  const decided = statsSentence(statsCauses, cause, run);
  if (['priority', 'first_choice'].includes(cause)) return decided;
  const gone = lost('failed_before', 'used_last_time', 'did_not_start')
    || (['only_option', 'next_choice'].includes(cause) && lost(...statsBlocked));
  return gone ? because(gone) : asked || decided;
}

// What the opened run adds to the reason in its row.
function furtherReason(run) {
  const { scope, cause, mode, pace } = run.why;
  const facts = [statsSentence(statsScopes, scope, run)];
  // Of one model there is no other option.
  if (scope !== 'model' || cause !== 'only_option') facts.push(statsSentence(statsCauses, cause, run));
  if (pace && ['most_unused', 'rotation', 'chooser', 'all_ahead_of_pace'].includes(cause)) {
    facts.push(label(run.provider) + ' was ' + statsShare(Math.abs(pace.ahead)) + (pace.ahead > 0 ? ' ahead of' : ' under') + ' pace');
  }
  const name = snapshot.modes?.all.find(m => m.id === mode)?.name;
  if (name) facts.push(name + ' mode was on');
  // The row has the first one, and a provider that was passed over its own line.
  const said = [shortReason(run)].concat((run.why.passed_over || []).map(p => statsSentence(statsReasons, p.reason.is, label(p.provider), p.reason)));
  return facts.filter(fact => fact && !said.includes(fact)).map(fact => fact + '.').join(' ');
}

// --- Graphs. One bucket is one unit wide, and 0 to 100 goes from the bottom up.

const statsStarts = () => statsPage.report.buckets.map(Date.parse);

// When a bucket begins and ends. Today ends at midnight, also when the clocks change.
function statsStep(i) {
  const starts = statsStarts();
  const from = starts[i];
  if (i + 1 < starts.length) return [from, starts[i + 1]];
  if (!statsByDay()) return [from, from + (from - starts[i - 1])];
  const day = new Date(from);
  return [from, new Date(day.getFullYear(), day.getMonth(), day.getDate() + 1).getTime()];
}

const statsByDay = () => ['week', 'month'].includes(statsPage.report.period);

function statsBucket(i) {
  const [from, until] = statsStep(i);
  const { period } = statsPage.report;
  return period === 'hour' ? clock.format(from)
    : period === 'day' ? clock.format(from) + ' – ' + clock.format(until) : calendarDay(from);
}

// The bucket of a time and where it is on the graph. Days can be an hour shorter or longer.
function statsPlace(time) {
  const bucket = Math.max(0, statsStarts().findLastIndex(start => start <= time));
  const [from, until] = statsStep(bucket);
  return { bucket, x: bucket + Math.min(1, (time - from) / (until - from)) };
}

function statsWhen(time) {
  if (new Date(time).toDateString() === new Date(now).toDateString()) return clock.format(time);
  return now - time < 6 * 86400000 ? usageTime(time) : date.format(time) + ' ' + clock.format(time);
}

// `show(i)` writes the numbers of a bucket, or those at rest without one, and
// returns them as a sentence.
function statsGraph({ key, name, top, lines, dots = [], show }) {
  const { buckets } = statsPage.report;
  const n = buckets.length;
  const drawing = svg('svg', { viewBox: '0 0 ' + n + ' 100', preserveAspectRatio: 'none', 'aria-hidden': true });
  for (const [classes, d] of lines) if (d) drawing.append(svg('path', { class: classes, d }));
  const band = el('span', 'stats-band');
  const plot = group('stats-plot', band, drawing);
  for (const [classes, x, y] of dots) {
    const dot = el('i', 'stats-dot ' + classes);
    dot.style.left = point(100 * x / n);
    dot.style.bottom = point(y);
    plot.append(dot);
  }
  plot.tabIndex = 0;
  plot.dataset.key = key;
  plot.setAttribute('role', 'slider');
  plot.setAttribute('aria-label', name);
  plot.setAttribute('aria-valuemin', '1');
  plot.setAttribute('aria-valuemax', String(n));
  const inspect = i => {
    band.hidden = i === undefined;
    band.style.left = point(100 * i / n);
    band.style.width = point(100 / n);
    const text = show(i);
    plot.setAttribute('aria-valuenow', String((i ?? n - 1) + 1));
    plot.setAttribute('aria-valuetext', text);
  };
  const chosen = () => document.activeElement === plot ? statsPage.cursors[key] ?? n - 1 : undefined;
  plot.addEventListener('pointermove', event => {
    const box = plot.getBoundingClientRect();
    inspect(Math.max(0, Math.min(n - 1, Math.floor(n * (event.clientX - box.left) / box.width))));
  });
  plot.addEventListener('pointerleave', () => inspect(chosen()));
  plot.addEventListener('focus', () => inspect(chosen()));
  plot.addEventListener('blur', () => inspect());
  plot.addEventListener('keydown', event => {
    const i = chosen();
    const next = { ArrowRight: i + 1, ArrowUp: i + 1, ArrowLeft: i - 1, ArrowDown: i - 1, Home: 0, End: n - 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    statsPage.cursors[key] = Math.max(0, Math.min(n - 1, next));
    inspect(chosen());
  });
  inspect();
  const days = statsByDay();
  const stamp = i => (days ? calendarDay : clock.format)(Date.parse(buckets[i]));
  const scale = group('stats-scale', el('span', '', top), el('span', '', '0'));
  scale.setAttribute('aria-hidden', 'true');
  const axis = group('stats-axis', el('span', '', stamp(0)), el('span', '', stamp(Math.floor(n / 2))), el('span', '', days ? 'Today' : 'Now'));
  return group('stats-graph', plot, scale, axis);
}

// The numbers beside a sample of their line.
function statsKey(classes, name) {
  const node = el('span', 'stats-key');
  const sample = el('i', classes);
  sample.setAttribute('aria-hidden', 'true');
  node.append(sample, el('span', '', name));
  return node;
}

function statsAgents() {
  const { agents } = statsPage.report;
  const section = statsSection('Agents');
  const seen = agents.filter(Boolean);
  if (!seen.length) {
    section.append(el('p', 'stats-none', 'No samples in this period'));
    return section;
  }
  const most = key => Math.max(...seen.map(sample => sample[key]));
  const peak = { running: most('running'), waiting: most('waiting'), slots: most('slots') };
  const top = Math.max(1, ...Object.values(peak));
  const y = value => 100 - 100 * value / top;
  // A bucket nobody looked at stays empty.
  const steps = (key, closed, drawn = () => true) => {
    let path = '';
    let before = false;
    agents.forEach((sample, i) => {
      const here = !!sample && drawn(sample);
      if (here) path += (before ? 'V' : closed ? 'M' + i + ' 100V' : 'M' + i + ' ') + y(sample[key]) + 'H' + (i + 1);
      if (closed && here && !(agents[i + 1] && drawn(agents[i + 1]))) path += 'V100Z';
      before = here;
    });
    return path;
  };
  const heading = el('span', 'stats-time');
  const values = ['running', 'waiting', 'slots'].map(() => el('strong'));
  const show = i => {
    const sample = i === undefined ? peak : agents[i];
    heading.textContent = i === undefined ? 'Highest' : statsBucket(i);
    [sample?.running, sample?.waiting, sample?.slots].forEach((value, j) => { values[j].textContent = value ?? '—'; });
    return heading.textContent + ': ' + (sample ? sample.running + ' running, ' + sample.waiting + ' waiting, '
      + configCount(sample.slots, 'slot') : 'no sample');
  };
  const graph = statsGraph({ key: 'stats-agents', name: 'Agents', top, show, lines: [
    ['stats-limit', steps('slots', false)],
    ['stats-area', steps('running', true)],
    ['stats-line', steps('running', false)],
    ['stats-dashed', steps('waiting', false, sample => sample.waiting > 0)],
  ] });
  section.firstChild.append(heading);
  section.append(graph, group('stats-keys',
    group('', statsKey('stats-solid', 'Running'), values[0]),
    group('', statsKey('stats-dash', 'Waiting'), values[1]),
    group('', statsKey('stats-thin', 'Slots'), values[2])),
  el('p', 'stats-note', 'Sampled once a minute. Planned steps, second opinions and your coding app’s own agents are not included.'));
  return section;
}

function statsLimit({ provider, lines: all, five_hour_peak: peak }) {
  // An account can have readings that are all older than the period.
  const lines = all.filter(line => line.points.length);
  const box = group('stats-provider');
  const plan = snapshot.status?.providers?.find(p => p.provider === provider);
  const name = providerName(provider, 'h3');
  const quota = plan && usagePlan(plan).period;
  // That is the quota of the graph, not of a 5-hour reading alone.
  if (quota && (lines.length || !peak)) name.append(el('span', 'stats-quiet', quota));
  const heading = el('span', 'stats-time');
  box.append(group('stats-head', name, heading));
  const several = lines.length > 1;
  const table = group('stats-values');
  const addPeak = () => {
    const named = several || peak.account !== (lines[0]?.account ?? '');
    table.append(el('span', 'stats-peak', 'Highest 5-hour use' + (named ? ', ' + (peak.account || 'Default') : '')),
      el('strong', '', percent.format(peak.used) + '%'), el('span', 'stats-at', statsWhen(Date.parse(peak.at))));
  };
  if (!lines.length) {
    if (peak) {
      addPeak();
      box.append(table);
    } else heading.textContent = 'No readings';
    return box;
  }
  const paths = [];
  const dots = [];
  const latest = Math.max(...lines.map(line => Date.parse(line.points.at(-1).at)));
  const rows = lines.map(({ account, points }, index) => {
    const kind = 'stats-account-' + index % 4;
    const placed = points.map(p => ({ ...p, ...statsPlace(Date.parse(p.at)) }));
    const path = key => placed.map((p, i) => (p.joined && i ? 'L' : 'M') + p.x.toFixed(3) + ' ' + (100 - Math.min(100, p[key]))).join('');
    paths.push(['stats-dashed ' + kind, path('pace')], ['stats-line ' + kind, path('used')]);
    placed.forEach((p, i) => {
      if (p.reset) paths.unshift(['stats-reset', 'M' + p.x.toFixed(3) + ' 0V100']);
      // A line needs two points. Where one of several ends, it shows whose it is.
      if (i === placed.length - 1 || (!placed[i + 1].joined && (several || !p.joined || !i))) dots.push([kind, p.x, Math.min(100, p.used)]);
    });
    const used = el('strong');
    const pace = el('strong');
    table.append(statsKey('stats-dot ' + kind, several || account ? account || 'Default' : 'Used'), used,
      statsKey('stats-dash ' + kind, 'Pace'), pace);
    return { placed, used, pace, account };
  });
  const show = i => {
    heading.textContent = i === undefined ? statsWhen(latest) : statsBucket(i);
    const texts = rows.map(({ placed, used, pace, account }) => {
      const p = i === undefined ? placed.at(-1) : placed.find(q => q.bucket === i);
      used.textContent = p ? percent.format(p.used) + '%' : '—';
      pace.textContent = p ? percent.format(p.pace) + '%' : '—';
      return (several ? (account || 'Default') + ' ' : '')
        + (p ? used.textContent + ' used, pace ' + pace.textContent + (p.reset ? ', reset' : '') : 'no reading');
    });
    return heading.textContent + ': ' + texts.join('. ');
  };
  box.append(statsGraph({ key: 'stats-limit-' + provider, name: label(provider) + ' limit', top: '100%', lines: paths, dots, show }), table);
  if (peak) addPeak();
  return box;
}

function statsLimits() {
  const section = statsSection('Limits and pace');
  const { limits } = statsPage.report;
  section.append(...limits.map(statsLimit));
  if (!limits.length) section.append(el('p', 'stats-none', 'No provider with a limit'));
  return section;
}

// --- Numbers

function statsSection(title, ...more) {
  const node = el('section', 'stats-section');
  node.append(group('stats-head', el('h2', '', title), ...more));
  return node;
}

function statsNumber(value, tag = 'span') {
  const node = el(tag, '', shortCount(value));
  node.title = value.toLocaleString('en');
  return node;
}

function statsEstimate() {
  const { comparison, providers: used } = statsPage.report.work;
  const { with: chosen, choices, estimate, left_out: left } = comparison;
  const menu = modelMenu(select('stats-model', 'Compared with', choices.map(c => [c.id, c.name]), chosen.id, compareStatsWith));
  const section = statsSection('Compared with', menu);
  if (estimate) {
    const { net, saved, extra } = estimate;
    const headline = el('strong', '', net ? shortCount(Math.abs(net)) + (net > 0 ? ' saved' : ' extra') : 'No difference');
    headline.title = Math.abs(net).toLocaleString('en') + ' tokens';
    section.append(group('stats-net', group('', headline, el('p', '', 'Estimated net, in ' + chosen.name + ' input tokens')),
      group('stats-sides', el('span', '', 'Saved'), statsNumber(saved, 'strong'), el('span', '', 'Extra'), statsNumber(extra, 'strong'))));
  } else section.append(el('p', 'stats-none', 'No run can be compared yet'));
  const total = used.reduce((sum, p) => sum + p.runs, 0);
  const about = button('stats-about', 'stats-row', '', () => aboutEstimate(comparison));
  about.setAttribute('aria-haspopup', 'dialog');
  about.append(el('span', '', left.runs ? 'Leaves out ' + left.runs + ' of ' + configCount(total, 'run') : 'Covers every run'),
    el('span', 'stats-quiet', left.tokens ? shortCount(left.tokens) + ' known tokens' : ''), icon('next'));
  section.append(about);
  return section;
}

// A day without a time is the same day everywhere.
const statsRateDay = new Intl.DateTimeFormat('en-GB', { day: 'numeric', month: 'short', year: 'numeric', timeZone: 'UTC' });

function aboutEstimate({ with: chosen, rates_from: read, estimate, left_out: left }) {
  usageDialog('About this estimate', 'info', dialog => {
    const say = text => dialog.append(el('p', '', text));
    say('It shows what the same tokens would have been worth on ' + chosen.name + '. That model might have needed more or fewer.');
    say('Each token counts at the published rate of its model, as of ' + statsRateDay.format(Date.parse(read))
      + '. Some models have a higher rate for long prompts.');
    if (!left.runs && !estimate?.maybe_higher) return;
    dialog.append(el('h3', '', 'What it leaves out'));
    if (left.runs) {
      say(configCount(left.runs, 'run') + (left.tokens ? ' with ' + shortCount(left.tokens) + ' known tokens' : '')
        + '. Only finished runs with complete counts and known rates are compared.');
    }
    if (left.unknown_models.length) say('No known rate: ' + left.unknown_models.join(', ') + '.');
    if (estimate?.maybe_higher) {
      say(configCount(estimate.maybe_higher, 'compared run') + ' may have had a long prompt. The higher rate is not included for '
        + (estimate.maybe_higher === 1 ? 'it.' : 'them.'));
    }
  });
}

function statsTokens() {
  const { providers: used } = statsPage.report.work;
  // Written to the cache is input that had to be read.
  const kinds = counts => [counts.input + counts.cache_write + counts.cache_write_long, counts.cache_read, counts.output];
  const sum = rows => rows.reduce((all, row) => all.map((n, i) => n + row[i]), [0, 0, 0]);
  const total = sum(used.flatMap(p => p.models.map(kinds))).reduce((a, b) => a + b);
  const missing = used.some(p => p.open || p.partial || p.uncounted);
  const amount = el('strong', 'stats-total', total ? tokenCount(total, !missing) : missing ? 'Not counted' : 'None');
  amount.title = total ? total.toLocaleString('en') : '';
  const section = statsSection('Tokens', amount);
  const table = el('table', 'stats-tokens');
  const row = (head, counts, classes) => {
    const line = el('tr', classes);
    line.append(head, ...(counts || ['', '', '']).map(n => n === '' ? el('td') : statsNumber(n, 'td')));
    return line;
  };
  const head = el('thead');
  const titles = el('tr');
  for (const text of ['Model', 'Input', 'Cached', 'Output']) {
    const cell = el('th', '', text);
    cell.scope = 'col';
    titles.append(cell);
  }
  head.append(titles);
  table.append(head);
  for (const { provider, runs, open, partial, uncounted, models } of used) {
    const body = el('tbody');
    const name = el('th');
    name.scope = 'rowgroup';
    const title = providerName(provider);
    title.append(el('span', 'stats-quiet', configCount(runs, 'run')));
    name.append(title);
    body.append(row(name, models.length > 1 && sum(models.map(kinds))));
    for (const model of models) {
      const cell = el('th', '', model.model);
      cell.scope = 'row';
      cell.title = model.model;
      body.append(row(cell, kinds(model), 'stats-model'));
    }
    const gaps = [[open, 'still running'], [partial, 'partly counted'], [uncounted, 'not counted']].filter(([count]) => count);
    if (gaps.length) {
      const cell = el('td', '', gaps.map(([count, text]) => count + ' ' + text).join(', '));
      cell.colSpan = 4;
      const line = el('tr', 'stats-gaps');
      line.append(cell);
      body.append(line);
    }
    table.append(body);
  }
  section.append(table);
  return section;
}

// --- Runs

// icon, colour and words, as for the steps of a swarm. A run that is done needs none.
function statsOutcome(run) {
  if (run.open) return ['run', 'good', 'Running'];
  if (!run.outcome) return ['you', 'quiet', 'Ended, result unknown'];
  return {
    failed: ['cross', 'bad', run.started_at ? 'Failed' : 'Failed before start'],
    timed_out: ['wait', 'bad', 'Timed out'],
    stopped: ['stop', 'quiet', 'Stopped'],
    interrupted: ['pause', 'attention', 'Interrupted'],
  }[run.outcome];
}

function statsRunTokens({ tokens, counted, open, started_at: started }) {
  if (tokens) {
    return (counted === 'partial' ? 'At least ' : '') + [[tokens.input + tokens.cache_write + tokens.cache_write_long, 'input'],
      [tokens.cache_read, 'cached'], [tokens.output, 'output']].map(([n, kind]) => shortCount(n) + ' ' + kind).join(', ');
  }
  return open ? 'Not counted yet' : started ? 'Not counted' : 'None';
}

function statsRun(run) {
  const key = 'stats-run-' + run.id;
  const expanded = statsPage.open === run.id;
  const started = Date.parse(run.started_at);
  const ended = Date.parse(run.ended_at);
  const title = run.step || run.job || taskName(run.kind) || label(run.provider);
  const outcome = statsOutcome(run);
  const result = outcome?.[2] || 'Done';
  const reason = shortReason(run);
  const row = button(key, 'stats-run', '', () => {
    statsPage.open = expanded ? null : run.id;
    render(key);
    if (!expanded) controlFor(key)?.parentElement.scrollIntoView({ block: 'nearest' });
  });
  const logo = providerLogo(run.provider);
  const name = group('stats-title', el('strong', '', title));
  if (run.number > 1) name.append(el('span', 'stats-try', 'Try ' + run.number));
  if (run.step && run.job) name.append(el('span', 'stats-quiet', run.job));
  const state = group('stats-state');
  if (outcome) {
    state.classList.add(outcome[1]);
    state.append(icon(outcome[0]));
    state.title = result;
  }
  const time = finite(started) ? started : ended;
  state.append(el('time', '', finite(time) ? statsWhen(time) : ''));
  row.append(logo, name, state, el('span', 'stats-why', reason), el('span', 'stats-with', run.model));
  row.setAttribute('aria-expanded', String(expanded));
  row.setAttribute('aria-label', [title, run.job, label(run.provider) + ' ' + run.model, reason, result,
    finite(time) && statsWhen(time)].filter(Boolean).join(', '));
  const box = group('stats-entry', row);
  if (expanded) box.append(statsRunDetails(run, result, finite(started) && finite(ended) ? span(ended - started) : ''));
  return box;
}

function statsRunDetails(run, result, took) {
  const details = group('stats-details');
  const further = furtherReason(run);
  if (further) details.append(el('p', '', further));
  const passed = run.why.passed_over || [];
  if (passed.length) {
    const list = el('ul');
    for (const each of passed) {
      const item = el('li');
      item.append(providerLogo(each.provider), el('span', '', passedOver(each)));
      list.append(item);
    }
    details.append(el('h3', '', 'Not chosen'), list);
  }
  const facts = el('dl');
  const fact = (name, value) => { if (value) facts.append(el('dt', '', name), el('dd', '', value)); };
  fact('Job', run.job);
  fact('Step', run.step);
  fact('Model', run.model + (run.effort ? ', ' + effortName(run.effort).toLowerCase() + ' effort' : ''));
  fact('Task', [run.kind && taskName(run.kind), run.difficulty && label(run.difficulty).toLowerCase()].filter(Boolean).join(', '));
  fact('Result', result + (took ? (run.outcome === 'done' ? ' in ' : ' after ') + took : ''));
  fact('Tokens', statsRunTokens(run));
  details.append(facts);
  return details;
}

function statsRuns() {
  const { page, providers: used } = statsPage.report.work;
  const { provider } = statsPage;
  const ids = used.map(p => p.provider);
  if (provider && !ids.includes(provider)) ids.push(provider);
  const menu = modelMenu(select('stats-provider', 'Provider', [['', 'All providers'], ...ids.map(id => [id, label(id)])],
    provider || '', id => changeStats({ provider: id || null })));
  // Until the answer to a new choice is there, the list is that of the one before.
  const listed = statsPage.asked.provider;
  const count = used.reduce((sum, p) => sum + (!listed || p.provider === listed ? p.runs : 0), 0);
  const section = statsSection('Runs', el('span', 'stats-quiet', count.toLocaleString('en')), menu);
  section.append(...page.runs.map(statsRun));
  if (!page.runs.length) section.append(el('p', 'stats-none', 'No ' + (listed ? label(listed) + ' ' : '') + 'runs in this period'));
  if (page.more) section.append(button('stats-earlier', 'stats-row stats-earlier', 'Show earlier runs', showEarlierRuns));
  return section;
}

// --- The page

function openLocalHistory() {
  selectTab($('#pace'));
  activity = { top: 0, tab: 'Tools', history: true };
  render('title', 0);
}

function statsNotice({ recording, kept_from: kept }) {
  const texts = [];
  if (!recording) texts.push('Recording is off. New runs are missing here.');
  if (kept) texts.push('Runs and agents are kept from ' + calendarDay(Date.parse(kept)) + '. Limits have their own history.');
  return texts.length ? group('stats-notice', group('', ...texts.map(text => el('p', '', text))),
    button('stats-history', 'link', 'Local history', openLocalHistory)) : '';
}

function renderStats() {
  const { report, error, period, loading } = statsPage;
  statsPage.drawn = statsPage.version;
  const tabs = segmentedControl('Period', statsPeriods.map(([id, text]) => [id, text, 'stats-' + id]), period,
    id => changeStats({ period: id }));
  content.append(group('stats-periods', tabs));
  if (error) {
    content.append(el('p', 'alert', 'Couldn’t read stats. ' + error),
      group('stats-retry', button('stats-retry', 'link', 'Try again', () => loadStats())));
  }
  if (!report) {
    if (!error) content.append(el('p', 'empty', 'Reading stats…'));
    return;
  }
  const page = group('stats-page');
  page.classList.toggle('stats-old', loading && JSON.stringify(statsPage.asked) !== JSON.stringify(statsChoice()));
  page.setAttribute('aria-busy', String(loading));
  content.append(page);
  page.append(statsNotice(report));
  const { work } = report;
  const runs = work?.providers.length > 0;
  if (runs) page.append(statsEstimate());
  else page.append(el('p', 'empty', work ? 'No runs in this period' : 'No runs recorded yet'));
  page.append(statsAgents(), statsLimits());
  if (runs) page.append(statsTokens(), statsRuns());
}
