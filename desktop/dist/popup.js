'use strict';

const main = $('main');
const login = $('#login');
const refresh = $('#refresh');
const percent = new Intl.NumberFormat('en', { maximumFractionDigits: 0, roundingMode: 'halfEven' });
let snapshot;
let view = 'pace';
let requesting = false;
let changingLogin = false;

function providerName(name, tag = 'span', text = label(name)) {
  const node = group('name');
  if (providers.includes(name)) node.append(providerLogo(name));
  node.append(el(tag, '', text));
  return node;
}

function ago(time) {
  const age = now - time;
  return age < 60000 ? 'Just now' :
    age < 3600000 ? Math.floor(age / 60000) + 'm ago' :
    age < 86400000 ? Math.floor(age / 3600000) + 'h ago' : date.format(time);
}

function reading(value) {
  const time = Date.parse(value);
  if (!finite(time)) return el('span', 'read', 'Never read');
  const stamp = el('span', 'read', ago(time));
  stamp.title = 'Last read ' + date.format(time) + ' at ' + clock.format(time);
  return stamp;
}

// How a quota stands, decided in the app for the menu bar and this page alike.
function verdictOf(provider, quota, account) {
  return snapshot.verdicts?.find(v => v.provider === provider.provider && v.quota === quota?.quota
    && v.account === (account?.account || '')) || { heat: 'dim', trend: 'unknown' };
}

function verdict({ trend, off }) {
  const amount = Math.abs(off) < .5 ? '<1' : String(Math.round(Math.abs(off)));
  const [symbol, words] = {
    to_spare: ['under', amount + '% to spare'],
    on_track: ['even', 'On track'],
    too_fast: ['ahead', amount + '% too fast'],
    faster: ['ahead', 'Faster lately'],
    slower: ['under', 'Slower lately'],
  }[trend] || [null, 'Not known yet'];
  const node = group('verdict', el('span', '', words));
  node.title = trend === 'faster' ? 'The last 24 hours used more than the limit allows until it resets'
    : trend === 'slower' ? 'More is used than evenly, but the last 24 hours used little enough to last'
    : 'Compared with using the limit evenly until it resets';
  if (symbol) node.prepend(icon(symbol));
  return node;
}

function forecast(account, estimate) {
  const limit = Date.parse(estimate?.hits_limit_at);
  const reset = Date.parse(account?.resets_at);
  let text = 'No estimate yet';
  let tone = 'muted';
  if (reset <= now) {
    text = 'Waiting for a new reading';
  } else if (account?.used_pct >= 100) {
    text = 'Limit reached';
    tone = 'alarm';
  } else if (finite(limit)) {
    text = limit > now ? 'Limit likely ' + when(limit) : 'Limit may be reached';
    tone = 'alarm';
  } else if (estimate?.hits_limit_at === null) {
    text = 'Should last until reset';
    tone = '';
  }
  const node = el('span', 'forecast ' + tone);
  node.append(el('span', '', text));
  if (finite(limit) && limit > now && tone === 'alarm' && account.used_pct < 100) {
    node.append(el('small', '', 'in ' + inHours(limit - now)));
  }
  if (finite(estimate?.pct_per_day)) {
    const basis = estimate.basis === 'last_24h' ? 'last 24 hours' : 'average since reset';
    const projection = estimate.projected_pct_at_reset;
    const detail = finite(projection) && projection < 100
      ? ' · About ' + percent.format(projection) + '% used at reset' : '';
    node.title = estimate.pct_per_day + '% per day (' + basis + ')' + detail;
  }
  return node;
}

function point(pct) {
  return Math.max(0, Math.min(100, pct)) + '%';
}

function meter(used) {
  const node = svg('svg', { class: 'bar', 'aria-hidden': true });
  const track = { y: '25%', height: '50%', rx: 3.5 };
  node.append(svg('rect', { ...track, class: 'track', width: '100%' }));
  if (finite(used)) node.append(svg('rect', { ...track, class: 'fill', width: point(used) }));
  return node;
}

// What the last day used, every two hours. Heights share one scale over all
// providers, so that a tall bar means the same everywhere.
function useChart(estimate, level, size) {
  const { width, height, gap } = size;
  const steps = estimate.recent;
  const every = (snapshot.forecasts || []).filter(f => mainQuotas.has(f.provider + '/' + f.quota)).flatMap(f => f.recent || []);
  const top = Math.max(3, level || 0, ...every.map(n => n ?? 0), ...steps.map(n => n ?? 0));
  const node = svg('svg', { class: 'chart', viewBox: `0 0 ${width} ${height}`, 'aria-hidden': true });
  const y = n => n / top * (height - 2);
  const step = (width + gap) / steps.length;
  const rect = (kind, i, from, to) => node.append(svg('rect', { class: kind, x: i * step,
    y: height - to, width: step - gap, height: to - from, rx: Math.min(size.rx, (to - from) / 2) }));
  steps.forEach((used, i) => {
    if (used === null) return;
    if (used < .05) return rect('none', i, 0, 1);
    const line = finite(level) ? y(level) : 0;
    // Too small to split: the whole step takes the colour.
    if (!size.line) return rect(y(used) > line + .5 ? 'over' : 'use', i, 0, Math.max(1.5, y(used)));
    if (line) rect('use', i, 0, Math.max(1.5, Math.min(y(used), line)));
    if (y(used) > line + .5) rect('over', i, line ? line + 1.5 : 0, Math.max(y(used), line + 2.5));
  });
  if (size.line && level > 0) {
    node.append(svg('path', { class: 'level', d: `M0 ${height - y(level)}H${width}` }));
  }
  return node;
}

const tiny = { width: 64, height: 18, gap: 1.5, rx: 1 };
const large = { width: 302, height: 72, gap: 8, rx: 2.5, line: true };

// The use every two hours that just lasts until the reset.
function lastingUse(account) {
  const hours = (Date.parse(account?.resets_at) - now) / 3600000;
  return hours > 2 && account.used_pct < 100 ? (100 - account.used_pct) / hours * 2 : null;
}

const hasHistory = estimate => estimate?.recent?.filter(n => n !== null).length > 1;

// What the marks on the bar and in the chart stand for, and how the use compares.
function detailBox(estimate, account, judged, takenAt) {
  const box = group('history');
  const key = (symbol, name, ...value) => box.append(group('row key', symbol, el('span', '', name), group('value', ...value)));
  const level = lastingUse(account);
  if (hasHistory(estimate)) {
    const used = estimate.recent.reduce((sum, n) => sum + (n ?? 0), 0);
    box.append(
      group('row', el('strong', '', 'Last 24 hours'), el('strong', '', percent.format(used) + '% used')),
      useChart(estimate, level, large),
      group('row axis', el('span', '', '24 h ago'), el('span', '', '12 h ago'), reading(takenAt)));
    if (level) {
      const line = svg('svg', { class: 'chart', viewBox: '0 0 20 8', 'aria-hidden': true });
      line.append(svg('path', { class: 'level', d: 'M0 4H20' }));
      key(line, 'Lasts until reset', el('b', '', level.toFixed(1) + '% every 2 h'));
    }
  } else {
    key('', 'Last read', reading(takenAt));
  }
  if (finite(account?.line_pct)) {
    const mark = el('span', 'mark-key');
    key(mark, 'On track', judged.trend === 'on_track' ? '' : verdict(judged), el('b', '', percent.format(account.line_pct) + '%'));
  }
  return box;
}

// A fixed 0–100 scale, with a separate cursor for today's target.
function bar(used, target) {
  const node = meter(used);
  for (let n = 10; n < 100; n += 10) {
    node.append(svg('line', { class: 'notch', x1: point(n), x2: point(n), y1: '25%', y2: '75%' }));
  }
  if (finite(target)) {
    node.append(svg('rect', { class: 'marker', x: point(target), transform: 'translate(-1 0)',
      width: 2, height: '100%', rx: 1 }));
  }
  return node;
}

const quotaName = quota => quota.monthly ? 'Monthly' : label(quota.quota);

const usedText = account => finite(account?.used_pct) ? percent.format(account.used_pct) + '% used' : 'Usage unknown';

function evenUse({ line_pct: target }) {
  if (!finite(target)) return '';
  const even = el('span', 'legend', 'On track: ' + percent.format(target) + '%');
  even.title = 'Used evenly until the reset, ' + percent.format(target) + '% would be gone by now';
  return even;
}

function resets(account) {
  const reset = Date.parse(account?.resets_at);
  if (!finite(reset)) return '';
  const countdown = el('span', 'resets', reset > now ? 'Resets in ' : 'Reset due');
  if (reset > now) countdown.append(el('b', '', inHours(reset - now)));
  countdown.title = 'Reset ' + date.format(reset) + ' at ' + clock.format(reset);
  return countdown;
}

function note(symbol, text) {
  return group('note ' + symbol, icon(symbol), el('span', '', text));
}

// Match the menu bar: active accounts first, then fresh, then furthest under pace.
function accountOrder(a, b) {
  if (a.inactive || b.inactive) return Number(!!a.inactive) - Number(!!b.inactive);
  return Number(!!a.stale) - Number(!!b.stale) || a.ahead - b.ahead;
}

function accountsOf(quota) {
  const accounts = [...(quota?.accounts || [])].sort(accountOrder);
  return accounts.length ? accounts : [null];
}

function estimateOf(provider, quota, account) {
  return snapshot.forecasts?.find(f => f.provider === provider.provider
    && f.quota === quota?.quota && (f.account || '') === (account?.account || ''));
}

function accountName(provider, account) {
  const parts = [];
  if (account?.account) parts.push(account.account);
  if (account?.inactive) parts.push('Inactive');
  else if (account?.account) parts.push('Active');
  if (account?.stale && provider.state !== 'stale') parts.push('Stale');
  return parts;
}

// Why new work stays away from a quota. It shows whether or not the provider is open.
function held(quota, prioritized) {
  const stopped = Date.parse(quota?.stopped_until);
  if (stopped > now) return note('pause', 'At its limit · Not used until ' + when(stopped));
  if (prioritized || !quota?.depleted) return null;
  const free = Date.parse(quota.free_at);
  if (free <= now) return null;
  return note('pause', finite(free) ? 'New work goes elsewhere until ' + when(free) : 'New work goes elsewhere for now');
}

// A further limit of a provider, or the same limit of another account.
function furtherLimit(provider, quota, account, primary, pause) {
  const judged = verdictOf(provider, quota, account);
  const estimate = estimateOf(provider, quota, account);
  const outlook = forecast(account, estimate);
  const box = group('extra ' + judged.heat);
  const parts = [...(primary ? [quotaName(quota)] : []), ...accountName(provider, account)];
  const heading = el('h3', '', parts.join(' · ') || label(quota.quota));
  const projected = estimate?.projected_pct_at_reset;
  if (estimate?.hits_limit_at === null && finite(projected) && projected < 99.5 &&
      Date.parse(account?.resets_at) > now && account.used_pct < 100) {
    outlook.firstChild.textContent = '≈' + percent.format(projected) + '% at reset';
    box.append(group('row', group('summary', heading, outlook), verdict(judged)));
  } else {
    box.append(group('row', heading, verdict(judged)), outlook);
  }
  if (account) {
    box.append(bar(account.used_pct, account.line_pct),
      group('row numbers', el('strong', '', usedText(account)), evenUse(account), resets(account)));
  }
  if (pause) box.append(pause);
  return box;
}

function credits(provider) {
  const available = (provider.credits || [])
    .filter(c => c.status === 'available' && Date.parse(c.expires_at) > now)
    .sort((a, b) => Date.parse(a.expires_at) - Date.parse(b.expires_at));
  const n = provider.credits?.length ? available.length : provider.available_credits;
  if (!(n > 0)) return '';
  let text = n === 1 ? '1 reset credit' : n + ' reset credits';
  if (available.length) {
    text += (n === 1 ? ' · Expires in ' : ' · First expires in ') + span(Date.parse(available[0].expires_at) - now);
  }
  return note('credit', text);
}

function resetAdvice(provider) {
  return (snapshot.status.reset_advice || []).filter(a => a.provider === provider.provider).map(advice => {
    const block = group('advice', el('strong', '', 'Reset advice'), el('p', '', advice.message));
    if (advice.command && !advice.message?.includes(advice.command)) {
      block.append(el('p', '', advice.command));
    }
    return block;
  });
}

function orderedQuotas(provider) {
  const rank = q => q.quota === 'gemini' && provider.provider === 'antigravity' ? 0
    : q.quota === 'weekly' ? 1 : 2;
  return [...(provider.quotas || [])].sort((a, b) => rank(a) - rank(b));
}

// The sign beside the forecast: it tells the cases apart without their colour.
function sign(heat, account) {
  if (heat === 'fine') {
    const seal = svg('svg', { class: 'glyph seal', viewBox: '0 0 16 16', 'aria-hidden': true });
    seal.append(svg('circle', { cx: 8, cy: 8, r: 7.2 }), svg('path', { d: 'M4.8 8.2l2.2 2.2 4.2-4.6' }));
    return seal;
  }
  return icon(account?.used_pct >= 100 ? 'pause' : 'wait');
}

// The quotas in the closed rows. Their charts share one scale.
let mainQuotas = new Set();

// Which providers the user opened or closed. A provider on its own starts open.
const opened = new Map();

function priorityStar(provider, on) {
  const name = label(provider);
  const star = rowAction('priority-' + provider, 'star', 'Prioritize ' + name,
    () => action('set_priority', { provider: on ? null : provider }));
  star.setAttribute('aria-pressed', String(on));
  star.title = on ? 'Turn off priority for ' + name
    : 'Use ' + name + ' first until it reaches your reserve. Named models and providers still take precedence.';
  return star;
}

function priorityLabel(state) {
  if (state === 'unavailable') return 'Priority paused';
  if (state === 'spent') return 'Prioritized · quota used up';
  return 'Prioritized';
}

function providerRow(provider, quota, account, open, heat, priority) {
  const key = 'provider-' + provider.provider;
  const head = button(key, 'provider', '', () => {
    opened.set(provider.provider, !open);
    render(key);
    document.getElementById(key + '-details')?.classList.toggle('opening', !open);
  });
  head.setAttribute('aria-expanded', String(open));
  if (open) head.setAttribute('aria-controls', key + '-details');
  const estimate = estimateOf(provider, quota, account);
  const outlook = forecast(account, estimate);
  const reset = resets(account);
  let spark = '';
  if (!open && heat !== 'dim' && hasHistory(estimate)) {
    spark = useChart(estimate, lastingUse(account), tiny);
    spark.classList.add('spark');
  }
  const line = (...parts) => {
    const row = el('span', 'row');
    row.append(...parts);
    return row;
  };
  const name = line(providerLogo(provider.provider), el('span', 'title', label(provider.provider)));
  if (priority) name.append(el('span', 'first', priority));
  const use = line(el('span', 'read', quotaName(quota)), spark,
    el('strong', '', usedText(account)), icon(open ? 'up' : 'down'));
  const title = line(name, use);
  title.classList.add('provider-title');
  head.append(title, bar(account?.used_pct, account?.line_pct), line(outlook, reset));
  outlook.prepend(sign(heat, account));
  head.setAttribute('aria-label', [label(provider.provider), priority, quotaName(quota), usedText(account),
    outlook.textContent.replace(/(?<!^)in (?=\d)/, ', in '), reset && reset.textContent]
    .filter(Boolean).join(', ').replace(/(\d) h\b/g, '$1 hours'));
  const heading = el('h2');
  heading.append(head);
  return heading;
}

function providerSection(provider, alone) {
  const quotas = orderedQuotas(provider);
  const [quota] = quotas;
  const [account] = accountsOf(quota);
  const judged = verdictOf(provider, quota, account);
  const open = opened.get(provider.provider) ?? alone;
  const prioritized = snapshot.status.prioritized === provider.provider;
  const priority = prioritized ? priorityLabel(snapshot.status.priority_state) : '';
  const section = el('section', 'usage ' + judged.heat);
  const heading = quota ? providerRow(provider, quota, account, open, judged.heat, priority)
    : providerName(provider.provider, 'h2');
  if (!quota) {
    if (priority) heading.append(el('span', 'first', priority));
    heading.append(reading(provider.reading_taken_at));
  }
  if (!alone || prioritized) heading.append(priorityStar(provider.provider, prioritized));
  section.append(heading);
  if (!quota && provider.state === 'fresh') section.append(el('p', 'note', 'No usage data yet'));
  if (provider.state !== 'fresh' || provider.reason) {
    const state = provider.state === 'unavailable' ? 'Unavailable' : provider.state === 'stale' ? 'Stale reading' : 'Reading failed';
    section.append(el('p', 'alert', state + (provider.reason ? ' · ' + provider.reason : '')));
  }
  const pause = held(quota, prioritized);
  if (pause) section.append(pause);

  const details = group('details');
  details.id = 'provider-' + provider.provider + '-details';
  if (open && quota) {
    const names = accountName(provider, account);
    if (names.length) details.append(el('p', 'account', names.join(' · ')));
    details.append(detailBox(estimateOf(provider, quota, account), account, judged, provider.reading_taken_at));
  }
  // A further limit in trouble shows by itself: the main one can look fine beside it.
  for (const [index, each] of quotas.entries()) {
    accountsOf(each).forEach((other, i) => {
      if (!index && !i) return;
      const trouble = !other?.inactive && ['warm', 'hot'].includes(verdictOf(provider, each, other).heat);
      const pause = !i && held(each, prioritized);
      if (open || trouble || pause) details.append(furtherLimit(provider, each, other, !i, pause));
    });
  }
  if (open || !quota) details.append(credits(provider));
  details.append(...resetAdvice(provider));
  if (details.childElementCount) section.append(details);
  return section;
}

// The sky at the user's own time of day. The sun rises in the morning, crosses
// the sky and sets in the evening; at night the moon takes its place.
const dayParts = [
  // From which hour, for how long, the way of its light, and how high it arches.
  { name: 'dawn', start: 5, hours: 5, from: [-8, 12], to: [6, -10], arch: 0 },
  { name: 'day', start: 10, hours: 6, from: [-30, 5], to: [28, 5], arch: 7 },
  { name: 'dusk', start: 16, hours: 4, from: [-2, -18], to: [10, 8], arch: 0 },
  { name: 'night', start: 20, hours: 9, from: [-34, 6], to: [24, 6], arch: 8 },
];

function sky() {
  const local = new Date(now);
  const hour = local.getHours() + local.getMinutes() / 60;
  const { name, start, hours, from, to, arch } = dayParts.findLast(part => hour >= part.start) || dayParts.at(-1);
  const done = (hour - start + 24) % 24 / hours;
  const [x, y] = from.map((n, i) => n + (to[i] - n) * done);
  const scene = svg('svg', { class: 'landscape', viewBox: '0 0 164 62', preserveAspectRatio: 'xMaxYMid slice', 'aria-hidden': true });
  const draw = (id, more = {}) => scene.append(svg('use', { href: '#' + id, ...more }));
  draw(name + '-sky');
  draw(name + '-light', { transform: `translate(${x.toFixed(1)} ${(y - arch * Math.sin(Math.PI * done)).toFixed(1)})` });
  draw('hills');
  if (name === 'night') draw('night-windows');
  return { name, scene };
}

// All providers together: is there a time when none of them is left?
function allTogether({ hours_left: hours, next_reset, gap, providers }) {
  const from = Date.parse(gap?.from);
  const until = Date.parse(gap?.until);
  if (until <= now) return null;
  const reset = Date.parse(next_reset) - now;
  const left = !finite(hours) || hours > 336 ? 'More than 2 weeks left' : inHours(hours * 3600000) + ' left';
  const [symbol, title, text] = gap && from <= now ? ['pause', 'No AI left right now', 'Back ' + when(until)]
    : gap ? ['wait', 'No AI left from ' + when(from), 'In ' + inHours(from - now) + ' · back ' + when(until)]
    : [null, 'Enough AI at this rate', left + (reset > 0 ? ' · next reset in ' + inHours(reset) : '')];
  const { name, scene } = sky();
  const heading = el('strong', '', title);
  if (symbol) heading.prepend(icon(symbol));
  const node = group('sky ' + name + (gap ? ' short' : ''), scene, heading, el('span', '', text));
  node.title = 'What is left of ' + providers.join(', ') + ' together, at the rate of the last 24 hours. When one '
    + 'runs out, its work moves to the others until it resets. Every plan counts as equally large.';
  return node;
}

// The mode: what new agents and swarms may use for now, with the bars it has in
// the welcome window. Burn first asks for how long.
let choosingBurn = false;

function modePicker({ all, home, active }) {
  const left = burnLeft(snapshot.modes);
  const on = choosingBurn ? 'burn' : active?.mode || home;
  const own = all.find(mode => mode.id === home)?.name;
  const choose = open => { choosingBurn = open; render('mode-burn'); };
  const start = minutes => { choosingBurn = false; action('set_mode', { mode: 'burn', minutes }); };
  const bar = group('mode-options', ...all.map(({ id, name, about }, index) => {
    const option = button('mode-' + id, 'mode', name, () => {
      if (id === 'burn') return left || choose(!choosingBurn);
      choosingBurn = false;
      if (id === on) return;
      action('set_mode', { mode: id, minutes: null });
    });
    option.classList.toggle('burn', id === 'burn');
    option.setAttribute('aria-pressed', String(id === on));
    option.title = id === home ? 'Closest to your own settings' : about;
    option.prepend(id === 'burn' ? flame() : strength(tiers[index]));
    return option;
  }));
  bar.setAttribute('role', 'group');
  bar.setAttribute('aria-label', 'Mode for new agents');
  const node = group('modes', bar);
  if (choosingBurn) {
    const reset = Date.parse(snapshot.together?.next_reset) - now;
    const times = [['1 hour', 60], ['4 hours', 240], ['24 hours', 1440]];
    // Burn may last 48 hours at most.
    if (reset > 60000 && reset <= 48 * 3600000) times.push(['Until reset, ' + inHours(reset), Math.floor(reset / 60000)]);
    node.append(group('row burn-head', el('strong', '', 'Burn for how long?'), button('burn-cancel', 'link', 'Cancel', () => choose(false))),
      el('p', 'burn-text', burnText),
      group('durations', ...times.map(([text, minutes]) => button('burn-' + text, 'burn-button', text, () => start(minutes)))));
  } else if (left) {
    node.append(group('row burn-on', el('span', 'burn-left', inHours(left) + ' left'),
      button('burn-off', 'link', 'Turn off', () => action('end_mode')),
      button('burn-more', 'burn-button', '+1 hour', () => action('extend_burn'))));
  } else if (active) {
    const order = id => all.findIndex(mode => mode.id === id);
    const note = group('mode-note', el('strong', '', order(active.mode) < order(home) ? 'Saving for now' : 'More for now'), ' · your setting is ');
    note.append(el('b', '', own));
    node.append(note);
  }
  return node;
}

function renderPace() {
  const { status, error, refresh_error, usage } = snapshot;
  if (activity) return renderActivity(usage);
  renderWelcome();
  if (refresh_error) content.append(el('p', 'alert', 'Refresh failed · ' + refresh_error));
  if (error) content.append(el('p', 'alert', 'Couldn’t read usage · ' + error));
  const visible = (status?.providers || []).filter(p => p.state !== 'unavailable' || p.provider === status.prioritized);
  const known = snapshot.config?.providers || [];
  const none = known.length && known.every(p => p.installed === false);
  if (!visible.length && !error) content.append(el('p', 'empty', none
    ? 'Install Claude Code, Codex or Antigravity. It shows up here by itself.'
    : 'No readings yet. Refresh to check usage.'));
  const all = visible.length > 1 && snapshot.together && allTogether(snapshot.together);
  if (all) content.append(all);
  if (visible.length && snapshot.modes) content.append(modePicker(snapshot.modes));
  mainQuotas = new Set(visible.map(p => p.provider + '/' + orderedQuotas(p)[0]?.quota));
  for (const provider of visible) content.append(providerSection(provider, visible.length === 1));
  if (usage) content.append(activityPreview(usage));
}

// The coding agent gives every job one of these ratings.
const ratings = ['low', 'medium', 'ultrahard'];
const taglines = { light: 'Cheap and fast', standard: 'Everyday work', frontier: 'The strongest' };
// The open page with everything open on it, and the pages behind it. Keeping
// this out of the DOM lets a new snapshot redraw the page as the user left it.
let at = { page: 'home' };
let trail = [];
let saving = false;
let message = '';
let rejected = false;
let showUndo = true;
let messageView = 'config'; // the tab the message belongs to
let pressed = false; // a button is held down
let shownPace;
let shownConfig;
let shownSwarm;

const settingsShown = () => JSON.stringify([snapshot?.config, snapshot?.modes?.auto, snapshot?.modes?.warn]);

function outdated() {
  if (view === 'pace') return snapshot !== shownPace;
  if (view === 'swarm') return JSON.stringify(snapshot?.swarm) !== shownSwarm;
  return settingsShown() !== shownConfig;
}

function button(key, classes, text, click) {
  const b = el('button', classes, text);
  b.dataset.key = key;
  b.addEventListener('click', () => {
    b.focus({ preventScroll: true }); // WebKit doesn't focus a clicked button.
    click();
  });
  return b;
}

function toggle(key, name, checked, click) {
  const b = button(key, 'toggle', '', click);
  b.setAttribute('role', 'switch');
  b.setAttribute('aria-label', name);
  b.setAttribute('aria-checked', String(checked));
  b.append(el('span', 'switch'));
  return b;
}

function switchRow(key, name, checked, edit) {
  return group('row ai-switch', el('h3', '', name), toggle(key, name, checked, () => save([edit])));
}

function select(key, name, options, current, change) {
  const menu = el('select');
  menu.dataset.key = key;
  menu.setAttribute('aria-label', name);
  for (const [value, text] of options) {
    const option = el('option', '', text);
    option.value = value;
    menu.append(option);
  }
  menu.value = current;
  // The page can't ask whether a native menu is open, so note what may open it.
  const opening = event => {
    if (event.key !== 'Tab') menu.dataset.open = 'true';
  };
  menu.addEventListener('mousedown', opening);
  menu.addEventListener('keydown', opening);
  menu.addEventListener('blur', () => delete menu.dataset.open);
  menu.addEventListener('change', () => {
    delete menu.dataset.open;
    menu.focus({ preventScroll: true });
    change(menu.value);
  });
  return menu;
}

function hint(text) {
  return el('p', 'description', text);
}

function rowAction(key, symbol, name, click) {
  const b = button(key, 'model-action ' + symbol, '', click);
  b.title = name;
  b.setAttribute('aria-label', name);
  b.append(icon(symbol));
  return b;
}

function addLink(key, text, click) {
  const b = button(key, 'link', text, click);
  b.prepend(icon('add'));
  return b;
}

function openPage(next) {
  at.top = main.scrollTop;
  at.focus = document.activeElement?.dataset.key;
  delete at.issue;
  trail.push(at);
  at = next;
  if (!rejected) message = '';
  render(next.start || (next.draft ? 'name' : 'title'), 0);
}

function leave() {
  at = trail.pop() || { page: 'home' };
}

function back() {
  leave();
  render(at.focus, at.top);
}

function openTask(kind) {
  openPage({ page: 'task', kind });
}

function openNewTask() {
  openPage({ page: 'add', draft: { name: '', description: '', tier: 'standard', models: [] } });
}

// --- What the config means. Every screen words it through these functions.

function list(words, last = 'and') {
  return words.length < 2 ? words.join('')
    : words.slice(0, -1).join(', ') + ' ' + last + ' ' + words.at(-1);
}

function ownList(task, rating = 'default') {
  return task?.pinned?.find(p => p?.difficulty === rating && p.models?.length)?.models;
}

// A list for every job wins over the level the task also names.
function levelOf(task) {
  return ownList(task) || !task.min_tier ? 'own' : task.min_tier;
}

function exceptions(task) {
  return ratings.filter(rating => ownList(task, rating));
}

// Keep summaries short even when the editor holds dozens of entries.
function order(config, picks, joiner = ', then ') {
  // Prioritized ones go first, whatever their place.
  picks = [...picks].sort((a, b) => !!b.prioritize - !!a.prioritize);
  const names = picks.slice(0, 2).map(p => entryName(config, p));
  if (picks.length > 2) names.push(picks.length - 2 + ' more');
  return names.join(joiner);
}

// What the prioritized models of a list do, or ''.
function prioritized(config, picks) {
  const names = picks.filter(p => p.prioritize && canWork(config, p))
    .map(p => findModel(config, p.model).name || p.model);
  if (!names.length) return '';
  return names.length === 1 ? names[0] + ' goes first, even when it’s used too fast, until its quota is used up.'
    : list(names) + ' go first and share the work, even when used too fast, until their quota is used up.';
}

function levelRule(config, tier) {
  const [first, next] = tiers.slice(tiers.indexOf(tier))
    .filter(t => levelEntries(config, t).some(p => canWork(config, p)));
  if (!first) return tier === 'frontier'
    ? 'Without a Frontier model, Frontier tasks and ultrahard jobs can’t run unless they have their own list.'
    : 'No model can take these tasks. Add one here or at a stronger level.';
  if (first !== tier) return label(first) + ' takes these tasks until ' + label(tier) + ' has a model in use.';
  const leads = prioritized(config, levelEntries(config, tier));
  if (leads) return leads + ' Then pace decides.' + (next ? ' If all are used too fast, ' + label(next) + ' steps in.' : '');
  return 'Models with some to spare go first.' + (next ? ' If all are used too fast, ' + label(next) + ' steps in.' : '');
}

function listRule(config, picks) {
  const active = picks.filter(p => canWork(config, p));
  if (!active.length) return 'No model in this list can work now. Turn on a provider or add another model.';
  if (active.length === 1) return 'Only ' + entryName(config, active[0]) + ' does this, even when it’s used too fast.';
  const first = prioritized(config, active);
  if (first) return first + ' Then the others are tried in order.';
  return 'Models are tried in order. If all are used too fast, the one closest to on track does it.';
}

// The closed line on a task page: who does jobs the main answer doesn't cover.
function ratingSummary(config, task) {
  const special = exceptions(task);
  const orders = new Set(special.map(rating => order(config, ownList(task, rating))));
  const frontier = levelOf(task) !== 'own' && task.min_tier !== 'frontier' && !special.includes('ultrahard');
  const parts = [];
  if (orders.size === 1) parts.push(label(list(special)) + ' jobs: ' + [...orders][0]);
  else if (orders.size) parts.push(label(list(special)) + ' jobs have their own lists');
  if (frontier) parts.push('Ultrahard jobs always use Frontier');
  return parts.join(' · ') || 'No, the same for every job';
}

// The ratings the main answer still decides.
function covered(task) {
  const special = exceptions(task);
  return ratings.filter(r => !special.includes(r) &&
    (r !== 'ultrahard' || levelOf(task) === 'own' || task.min_tier === 'frontier'));
}

function taskHint(task) {
  return task.description?.trim() || taskNames[task.kind]?.[1] || '';
}

// --- Home

// By shown name, so a task keeps its place when its level changes.
const alphabet = new Intl.Collator('en', { numeric: true });
function sortedTasks(config) {
  return [...config.kinds || []].sort((a, b) =>
    alphabet.compare(taskName(a.kind), taskName(b.kind)) || (a.kind < b.kind ? -1 : 1));
}

function symbol(where) {
  return where === 'own' ? icon('list') : strength(where);
}

function lineup(config, where) {
  const row = el('span', 'lineup');
  const entries = levelEntries(config, where).filter(e => shown(config, e));
  for (const pick of entries.slice(0, 4)) {
    const model = findModel(config, pick.model);
    const item = el('span', canWork(config, pick) ? '' : 'idle');
    if (providers.includes(model?.provider)) item.append(providerLogo(model.provider));
    const name = el('span', 'short-name', model?.name || pick.model);
    const effort = pick.effort && pick.effort !== 'auto' ? effortName(pick.effort) : '';
    name.title = name.textContent + (effort ? ' · ' + effort : '');
    item.append(name);
    if (effort) item.append(el('span', 'muted', effort));
    if (item.className) item.append('Off');
    row.append(item);
  }
  if (entries.length > 4) row.append(el('span', 'muted', '+' + (entries.length - 4) + ' more'));
  if (!entries.length) row.append('No models yet');
  return row;
}

function levelRow(config, tier) {
  const tagline = {
    light: 'Quick edits and simple checks',
    standard: 'Everyday coding and research',
    frontier: 'Complex decisions and reviews',
  };
  const entries = levelEntries(config, tier).filter(p => shown(config, p));
  const row = configRow('level-' + tier, label(tier), configCount(new Set(entries.map(p => p.model)).size, 'model'),
    tagline[tier], () => openPage({ page: 'level', tier }));
  row.prepend(symbol(tier));
  return row;
}

function configCount(n, noun) {
  return n + ' ' + noun + (n === 1 ? '' : 's');
}

function configLabel(name, detail) {
  const text = el('span', 'cfg-label', name);
  if (detail) text.append(el('span', 'cfg-detail', detail));
  return text;
}

function configRow(key, name, value, detail, click = () => openPage({ page: key })) {
  const row = button(key, 'cfg-row', '', click);
  row.append(configLabel(name, detail));
  if (value) row.append(el('span', 'cfg-value', value));
  row.append(icon('next'));
  return row;
}

function configHeading(title, caption) {
  return group('cfg-heading', el('h2', '', title), el('p', '', caption));
}

function setLevel(kind, level) {
  if (level === 'own') return openPage({ page: 'task', kind, own: true });
  // The menu may have been open while the config changed elsewhere.
  const task = snapshot.config?.kinds?.find(t => t.kind === kind);
  if (task) moveTask(task, level);
  else render();
}

// The native menu lies unseen over our drawing of its value.
function picker(mark, value, menu) {
  const drawn = group('level-value', el('span', '', value), icon('choose'));
  if (mark) drawn.prepend(mark);
  drawn.setAttribute('aria-hidden', 'true');
  return group('level', drawn, menu);
}

// The name opens the task. Its level remains a native quick-change menu.
function taskRow(config, task) {
  const { kind } = task;
  const level = levelOf(task);
  const own = level === 'own';
  const special = exceptions(task);
  const name = taskName(kind);
  const open = button('task-' + kind, 'cfg-open', '', () => openTask(kind));
  open.append(configLabel(name, special.length ? 'Custom for ' + list(special) + ' jobs' : ''));
  open.title = taskHint(task);
  const menu = select('set-' + kind, 'Level for ' + name,
    [...tiers.map(tier => [tier, label(tier)]), ['own', own ? 'Custom' : 'Custom list…']],
    level, next => setLevel(kind, next));
  menu.title = own ? order(config, ownList(task) || []) || 'Custom list' : 'Change level';
  const row = group('task-row cfg-task', open, menu, icon('next'));
  row.setAttribute('role', 'listitem');
  return row;
}

function renderTasks(config, head) {
  head.append(button('add', 'link', 'Add task', openNewTask));
  const tasks = sortedTasks(config);
  if (!tasks.length) content.append(el('p', 'empty', 'No tasks yet.'));
  for (const [custom, title] of [[true, 'Custom model lists'], [false, 'Assigned by level']]) {
    const rows = tasks.filter(task => (levelOf(task) === 'own') === custom);
    if (!rows.length) continue;
    const box = group('cfg-tasks', ...rows.map(task => taskRow(config, task)));
    box.setAttribute('role', 'list');
    box.setAttribute('aria-label', title);
    content.append(group('cfg-section', el('h3', '', title), box));
  }
}

function section(title, caption, action) {
  const row = group('row home-head', el('h2', '', title), el('span', 'caption', caption));
  if (action) row.append(action);
  return row;
}

function fileRow(config) {
  const edit = button('file', 'link', 'Open file', () => action('open_config'));
  edit.append(icon('edit'));
  return group('cfg-file', el('span', 'said', config?.path), edit);
}

function renderHome(config) {
  content.dataset.scene = 'moon';
  const models = catalog(config);
  const total = configCount(models.length, 'model');
  const companies = new Set(models.map(m => m.provider).filter(Boolean));
  const tasks = config.kinds || [];
  const custom = tasks.filter(task => levelOf(task) === 'own').length;
  const installed = config.providers.filter(p => isHere(config, p.name));
  const enabled = installed.filter(p => p.enabled).length;
  const { chooser, advisor } = config;
  const settings = group('cfg-section cfg-preferences', el('h3', '', 'Preferences'),
    configRow('providers', 'Providers', !installed.length ? 'None installed'
      : enabled === installed.length ? enabled + ' connected' : enabled + ' of ' + installed.length + ' on'));
  if (chooser) {
    const current = chooser.options.find(option => isChosen(chooser, option));
    const active = chooser.enabled && (chooser.found || isHere(config, chooser.provider));
    settings.append(configRow('chooser', 'Pacer AI', !active ? 'Off'
      : chooser.provider === 'auto' ? 'Automatic' : current?.label || chooser.cli_model_id));
  }
  if (advisor) settings.append(configRow('advisor', 'Advisor', advisor.enabled ? 'On' : 'Off'));
  settings.append(configRow('settings', 'App settings', '', 'Floating card, updates and setup'));
  content.append(group('cfg-home',
    configHeading('Configuration', total + ' across ' + configCount(companies.size, 'provider')),
    configRow('models', 'Models', total, 'Add models or edit their quotas'),
    group('cfg-section cfg-levels', el('h3', '', 'Choose models by task difficulty'),
      ...tiers.map(tier => levelRow(config, tier)),
      configRow('tasks', 'Task assignments', configCount(tasks.length, 'task'),
        custom ? configCount(custom, 'custom list') + (custom === 1 ? ' overrides' : ' override') + ' these levels'
          : 'Choose models for individual tasks')),
    settings));
}

function renderAppSettings(config) {
  const settings = group('cfg-settings');
  if (typeof config.live_card === 'boolean') {
    const card = switchRow('live-card', 'Floating card', config.live_card,
      { op: 'set_live_card', enabled: !config.live_card });
    card.title = 'Shows who is at work, on top of other windows. Drag it anywhere.';
    settings.append(card);
  }
  for (const [choice, name, title] of [
    ['auto', 'Switch modes automatically', 'Switches to Save when all plans are likely to run out. Never starts Burn.'],
    ['warn', 'Tell me when the pace changes', 'Shows a card when a provider is likely to run out and when it recovers.'],
  ]) {
    const on = snapshot.modes?.[choice];
    if (typeof on !== 'boolean') continue;
    const control = toggle('modes-' + choice, name, on, () => action('set_mode_choice', { choice, on: !on }));
    const row = group('row ai-switch', el('h3', '', name), control);
    row.title = title;
    settings.append(row);
  }
  if (typeof config.auto_update === 'boolean') {
    const updates = switchRow('auto-update', 'Automatic updates', config.auto_update,
      { op: 'set_auto_update', enabled: !config.auto_update });
    updates.title = 'Swarmyard ' + snapshot.version;
    settings.append(updates);
  }
  const again = button('onboarding', 'cfg-row', '', () => action('onboarding_open'));
  again.append(configLabel('Run setup again'), icon('edit'));
  content.append(settings, again, group('cfg-section', el('h3', '', 'Configuration file'),
    fileRow(config), hint('You can also change settings in chat.')));
}

// --- Changing a task's level

function moveEdits(task, tier) {
  // The level comes first: without one, Rust refuses to clear the only list.
  // Until the list is cleared it still decides, so stopping halfway, or undoing
  // the last step, leaves the task working as before.
  const edits = [];
  if (task.min_tier !== tier) edits.push({ op: 'set_kind_tier', kind: task.kind, tier });
  if (ownList(task)) edits.push({ op: 'set_pins', kind: task.kind, difficulty: 'default', models: [] });
  return edits;
}

function moveTask(task, tier, options) {
  const special = exceptions(task);
  const lists = ownList(task) ? '. Its custom list was removed'
    : special.length ? '. Custom choices for ' + list(special) + ' jobs stay in use' : '';
  save(moveEdits(task, tier), { ...options, text: taskName(task.kind) + ' now uses ' + label(tier) + lists });
}

// --- Choosing who does a task

function choice(key, mark, name, detail, chosen, click) {
  const row = button(key, 'choice cfg-choice', '', () => { if (!chosen) click(); });
  row.setAttribute('aria-pressed', String(chosen));
  if (mark) row.append(mark);
  const text = typeof name === 'string' ? configLabel(name, detail) : name;
  if (text.classList.contains('cfg-label')) text.classList.add('identity');
  row.append(text, el('span', 'radio'));
  return row;
}

function choiceGroup(question, rows) {
  const box = group('choices cfg-choices', ...rows);
  box.setAttribute('role', 'group');
  box.setAttribute('aria-label', question);
  return box;
}

function choices(question, ...rows) {
  content.append(el('h3', 'cfg-question', question), choiceGroup(question, rows));
}

function levelSummary(config, tier) {
  const entries = levelEntries(config, tier).filter(p => shown(config, p));
  const names = entries.slice(0, 2).map(p => findModel(config, p.model)?.name || p.model);
  if (entries.length > 2) names.push((entries.length - 2) + ' more');
  return list(names) || 'No models yet';
}

function taskRouting(config, tier) {
  const rule = levelRule(config, tier);
  const entries = levelEntries(config, tier).filter(p => shown(config, p));
  if (!entries.length) return content.append(hint(rule));
  const show = button('show-models', 'cfg-row', '', () => {
    at.allEntries = !at.allEntries;
    render('show-models');
  });
  show.setAttribute('aria-expanded', String(!!at.allEntries));
  show.append(configLabel(label(tier) + ' models', rule), icon(at.allEntries ? 'up' : 'down'));
  const box = group('cfg-section cfg-routing', show);
  if (at.allEntries) {
    for (const pick of entries) {
      const model = findModel(config, pick.model);
      const identity = model ? modelIdentity(model) : configLabel(pick.model, 'Not configured');
      box.append(group('cfg-member', identity, el('span', 'cfg-value', entryEffort(config, pick))));
    }
  }
  content.append(box);
}

function renderCustomOrder(config, slot, picks, empty) {
  listEditor(config, slot, 'Custom order');
  if (!picks.length) content.append(hint(empty));
  else if (!picks.some(p => canWork(config, p)) || picks.length === 1) content.append(hint(listRule(config, picks)));
}

// The same model choices apply when adding and editing a task.
function renderQuestion(config, task) {
  const creating = at.page === 'add';
  const saved = levelOf(task);
  const own = at.own ?? saved === 'own';
  const pick = tier => {
    if (creating) {
      at.own = false;
      at.draft.tier = tier;
      at.modelError = '';
      render();
    } else if (tier === saved) {
      at.own = undefined;
      render();
    } else moveTask(task, tier, { done: () => { at.own = undefined; } });
  };
  choices('Models for this task',
    ...tiers.map(tier => choice('use-' + tier, null, label(tier),
      levelSummary(config, tier), !own && task.min_tier === tier, () => pick(tier))),
    choice('use-own', null, 'Custom list', 'Choose individual models and their order', own, () => {
      at.own = true;
      render();
    }));
  if (at.modelError) content.append(fieldError(at.modelError));
  const overridden = !creating && !covered(task).length;
  if (overridden) content.append(hint('Each difficulty has its own list.'));
  if (!own) {
    if (!overridden) taskRouting(config, task.min_tier);
    return;
  }
  renderCustomOrder(config, 'default', ownList(task) || [], creating || saved === 'own'
    ? 'Add models in the order they should be tried.' : label(saved) + ' stays in use until you add a model.');
}

function renderRatings(config, task) {
  const grouped = levelOf(task) !== 'own';
  const text = taskHint(task);
  if (text) content.append(el('p', 'cfg-intro', text));
  content.append(configHeading(taskName(task.kind), 'Set a model list for each difficulty.'));
  for (const rating of ratings) {
    const picks = ownList(task, rating);
    content.append(configRow('rating-' + rating, label(rating),
      picks ? 'Custom list' : grouped && rating === 'ultrahard' ? 'Frontier' : 'Same list',
      picks ? order(config, picks) : '', () => openPage({ page: 'rating', kind: task.kind, rating })));
  }
  content.append(el('p', 'cfg-note', 'Your coding agent rates each job. ' + (grouped
    ? 'Unless you choose a custom list, ultrahard jobs use Frontier. Other jobs use the task’s level.'
    : 'Unless you choose a different list, all jobs use the task’s normal order.')));
}

function renderRating(config, task, rating) {
  const picks = ownList(task, rating) || [];
  const own = at.own || !!picks.length;
  const base = ownList(task);
  const tier = base ? null : rating === 'ultrahard' ? 'frontier' : task.min_tier;
  const same = choice('same', null, tier ? label(tier) : 'Same as other jobs',
    tier ? rating === 'ultrahard' && task.min_tier !== tier ? 'Ultrahard jobs go here by default' : levelSummary(config, tier)
      : base ? order(config, base) : 'No default models', !own, () => {
      if (picks.length) changeList(config, rating, [], 'same');
      else {
        at.own = undefined;
        render();
      }
    });
  const custom = choice('use-own', null, 'Custom list', 'Select models and their order', own, () => {
    at.own = true;
    render();
  });
  content.append(el('p', 'cfg-intro', 'For ' + taskName(task.kind) + ' jobs rated ' + rating + ' by your agent.'),
    choiceGroup('Models for ' + rating + ' jobs', [same, custom]));
  if (own) renderCustomOrder(config, rating, picks, 'Nothing changes until you add a model.');
  else if (tier) taskRouting(config, tier);
  else content.append(el('p', 'cfg-note', listRule(config, base || [])));
}

// --- Name, description, create, remove

function fieldError(text) {
  const error = el('p', 'field-error', text);
  error.setAttribute('role', 'alert');
  return error;
}

function taskField(key, title, placeholder) {
  const draft = at.draft;
  const multiline = key === 'description';
  const field = el(multiline ? 'textarea' : 'input');
  field.id = 'task-' + key;
  field.dataset.key = key;
  field.placeholder = placeholder;
  field.value = draft[key];
  const caption = el('label', '', title);
  caption.htmlFor = field.id;
  const head = group('row', caption);
  const box = group('task-field cfg-field', head, field);
  const count = el('span', 'muted');
  if (multiline) {
    field.rows = at.page === 'add' ? 2 : 1;
    field.maxLength = 500;
    count.textContent = field.value.length + ' / 500';
    head.append(count);
    const help = el('p', 'field-hint', 'Your agent uses this description to match work to the task. Limit 500 characters.');
    help.id = 'description-hint';
    field.setAttribute('aria-describedby', help.id);
    box.append(help);
  } else {
    field.autocomplete = 'off';
    field.required = true;
  }
  const error = fieldError(draft.error?.key === key ? draft.error.message : '');
  error.id = field.id + '-error';
  error.hidden = draft.error?.key !== key;
  if (!error.hidden) {
    field.setAttribute('aria-invalid', 'true');
    field.setAttribute('aria-errormessage', error.id);
  }
  box.append(error);
  field.addEventListener('input', () => {
    draft[key] = field.value;
    if (multiline) {
      count.textContent = field.value.length + ' / 500';
      resize();
    }
    if (!error.hidden) {
      draft.error = null;
      error.hidden = true;
      field.removeAttribute('aria-invalid');
      field.removeAttribute('aria-errormessage');
      resize();
    }
  });
  field.addEventListener('keydown', event => {
    if (event.key === 'Enter' && (event.metaKey || event.ctrlKey) && !event.isComposing) {
      event.preventDefault();
      if (at.page === 'add') createTask();
      else saveDescription();
    }
  });
  return box;
}

function createTask() {
  if (saving || at.created) return;
  const { name, description, tier, models } = at.draft;
  if (!name.trim()) {
    at.draft.error = { key: 'name', message: 'Enter a task name.' };
    render('name', 0);
  } else if (at.own && !models.length) {
    at.modelError = 'Add at least one model, or choose a level.';
    render('use-own');
    content.querySelector('.choices + .field-error')?.scrollIntoView({ block: 'nearest' });
  } else {
    const known = new Set((snapshot.config.kinds || []).map(t => t.kind));
    save([{ op: 'add_kind', kind: name, description, tier: at.own ? null : tier, models: at.own ? models : [] }], {
      field: 'name',
      // Only Rust knows the stored name: the new task is the one that was not
      // there before, even if its snapshot arrives late.
      done: () => { at.created = known; },
    });
  }
}

function saveDescription() {
  save([{ op: 'set_kind_description', kind: at.kind, description: at.draft.description }],
    { field: 'description', focus: 'edit-description', top: 0, done: () => { at.draft = null; } });
}

function renderNewTask(config) {
  const { draft } = at;
  content.append(taskField('name', 'Task name', 'Write release notes'),
    taskField('description', 'Description', 'Summarize what changed in a release for users.'));
  renderQuestion(config, { min_tier: draft.tier,
    pinned: at.own ? [{ difficulty: 'default', models: draft.models }] : [] });
}

function cancelDescription() {
  at.draft = null;
  render('edit-description', 0);
}

function renderDescription(task, head) {
  if (at.draft) {
    head.append(button('save-description', 'link', 'Save', saveDescription));
    content.append(taskField('description', taskName(task.kind), taskNames[task.kind]?.[1] || 'When should agents use this task?'));
    return;
  }
  const text = taskHint(task);
  const edit = button('edit-description', 'link', text ? 'Edit' : 'Add details', () => {
    at.draft = { description: task.description || '' };
    if (!rejected) message = '';
    render('description', 0);
  });
  edit.setAttribute('aria-label', text ? 'Edit description' : 'Add description');
  head.append(edit);
  if (text) content.append(el('p', 'cfg-intro', text));
}

function removalButton(key, action, question, explanation, confirm) {
  return button(key, 'destructive', action, () => {
    const page = editPage();
    confirmChange({
      title: question, description: explanation, action,
      onConfirm: () => {
        if (page !== editPage() || saving) return;
        controlFor(key)?.focus({ preventScroll: true });
        confirm();
      },
    });
  });
}

function renderRemoval(key, action, question, explanation, confirm) {
  content.append(group('removal cfg-removal', removalButton(key, action, question, explanation, confirm)));
}

function renderTaskRemoval(task) {
  renderRemoval('remove-task', 'Remove task', 'Remove “' + taskName(task.kind) + '”?',
    'This removes the task and its model choices. You can undo this change.', () => {
      const tasks = snapshot.config ? sortedTasks(snapshot.config) : [];
      const current = tasks.find(t => t.kind === task.kind);
      if (!unchanged(task, current)) return;
      const peers = tasks.filter(t => (levelOf(t) === 'own') === (levelOf(task) === 'own'));
      const index = peers.indexOf(current);
      const next = peers[index + 1] || peers[index - 1] || tasks.find(t => t !== current);
      save([{ op: 'remove_kind', kind: task.kind }],
        { done: leave, focus: next ? 'task-' + next.kind : 'add', text: taskName(task.kind) + ' removed' });
    });
}

// --- Pacer AI, Advisor and providers

function isChosen(chooser, option) {
  return option.provider === chooser.provider && option.cli_model_id === chooser.cli_model_id;
}

function renderChooser(chooser) {
  if (!chooser) return content.append(hint('Pacer AI is unavailable.'));
  const { enabled, found } = chooser;
  content.append(group('cfg-settings', switchRow('enable-chooser', 'Let AI choose a model', enabled,
    { op: 'set_chooser_enabled', enabled: !enabled }),
    hint('When several models have quota to spare, Pacer AI picks one. If it’s off or unavailable, they take turns.')));
  const options = chooser.options.filter(o => isHere(snapshot.config, o.provider));
  choices('Who decides?', ...options.map(option => {
    const { provider, cli_model_id, label: name } = option;
    const auto = provider === 'auto';
    const effort = provider === 'antigravity' && name.match(/ \((low|medium|high|xhigh|max|auto)\)$/);
    const identity = auto ? configLabel(name, 'Cheapest model on your largest plan')
      : modelIdentity(effort ? { ...option, label: name.slice(0, effort.index) } : option);
    const row = choice('choice-' + provider + '-' + cli_model_id, null, identity, '', isChosen(chooser, option), () =>
      save([{ op: 'set_chooser_model', provider, cli_model_id }]));
    if (effort) row.lastChild.before(el('span', 'cfg-value', effortName(effort[1])));
    return row;
  }));
  if (!options.length) content.append(hint('No models available.'));
  content.append(el('p', 'cfg-note', (found ? 'Currently using ' + found.label + '. ' : '') +
    'Each pick uses a little of the selected plan’s quota.'));
}

function renderProviders(config) {
  content.append(configHeading('Weekly reserves', 'Keep part of each plan for your own sessions.'));
  const installed = config.providers.filter(p => isHere(config, p.name));
  if (!installed.length) return content.append(el('p', 'empty', 'No providers installed.'));
  for (const p of installed) {
    const name = label(p.name);
    const enabled = toggle('enable-' + p.name, name, p.enabled, () =>
      save([{ op: 'set_provider_enabled', provider: p.name, enabled: !p.enabled }]));
    const field = el('input');
    field.type = 'number';
    field.min = '0';
    field.max = '90';
    field.step = 'any';
    field.value = p.reserve;
    field.dataset.key = 'reserve-' + p.name;
    field.setAttribute('aria-label', name + ' reserve percent');
    field.addEventListener('change', () => {
      if (!field.value || !field.checkValidity()) {
        field.value = p.reserve;
        feedback('Enter a reserve from 0 to 90%.', true);
      } else if (field.valueAsNumber !== p.reserve) {
        save([{ op: 'set_reserve', provider: p.name, reserve: field.valueAsNumber }], { errorKey: field.dataset.key });
      }
    });
    field.addEventListener('keydown', e => {
      if (e.key === 'Enter' && !e.isComposing) field.blur();
    });
    content.append(group('row cfg-provider', el('span', '', name), enabled,
      group('cfg-reserve', field, el('span', '', '%'))));
  }
  content.append(el('p', 'cfg-note', 'Reserve up to 90% per provider.' + (config.pace_slack > 0
    ? ' Swarmyard can go ' + config.pace_slack + '% over pace before switching providers.' : '')));
}

// --- Activity

function activityPeriod(usage) {
  return 'Last ' + configCount(usage.days || 7, 'day');
}

// Pace owns this page independently of the Config and Swarm navigation stacks.
let activity = null;

function backToPace() {
  const { top } = activity;
  activity = null;
  if (messageView === 'pace') message = '';
  render('activity', top);
}

function activityRow(name, detail, value, provider) {
  const row = el('li', 'cfg-activity-row');
  if (providers.includes(provider)) {
    const logo = providerLogo(provider);
    logo.alt = label(provider);
    row.append(logo);
  } else if (provider) detail = label(provider) + ' • ' + detail;
  row.append(configLabel(name, detail), el('span', 'cfg-value', value));
  return row;
}

function activityList(title, rows) {
  const list = el('ul', 'cfg-activity-list');
  list.setAttribute('aria-label', title);
  list.setAttribute('role', 'list');
  list.append(...rows);
  return list;
}

function activityCounts(usage) {
  const tools = (usage.tools || []).filter(Boolean).sort((a, b) => b.calls - a.calls);
  const picks = (usage.picks || []).filter(Boolean).sort((a, b) => b.count - a.count);
  const unknown = (usage.unknown_kinds || []).filter(Boolean);
  const calls = usage.calls ?? tools.reduce((total, item) => total + item.calls, 0);
  const period = activityPeriod(usage);
  if (calls || tools.length) {
    const heading = configHeading(configCount(calls, 'call'), period);
    if (usage.failed) heading.lastChild.append(el('span', 'cfg-failed', configCount(usage.failed, 'failure')));
    content.append(heading);
  } else if (!usage.error && !picks.length && !unknown.length) {
    content.append(el('p', 'empty', 'No activity recorded in the ' + period.toLowerCase() + '.'));
  } else if (picks.length || unknown.length) content.append(hint(period));
  if (tools.length) {
    const names = { agent_pick: 'Model selection', advise: 'Second opinions' };
    content.append(activityList('Tool calls', tools.map(item => {
      const row = activityRow(Object.hasOwn(names, item.tool) ? names[item.tool] : label(item.tool),
        item.failed ? configCount(item.failed, 'failure') : 'No failures', configCount(item.calls, 'call'));
      row.title = item.tool;
      if (item.failed) row.classList.add('cfg-failed');
      return row;
    })));
  }
  if (picks.length) content.append(group('cfg-section',
    el('h3', '', 'Model selections'), activityList('Selections by task and model', picks.map(pick =>
      activityRow(taskName(pick.kind), findModel(snapshot.config, pick.model)?.name || words(pick.model),
        pick.count, pick.provider)))));
  if (unknown.length) content.append(group('cfg-section',
    el('h3', '', 'Unknown tasks'), activityList('Unknown tasks', unknown.map(item =>
      activityRow(item.kind, '', configCount(item.calls, 'call')))),
    hint('Agents requested tasks that aren’t in your settings, so no model was selected.')));
}

function activityPreview(usage) {
  const open = button('activity', 'link', 'Activity', () => {
    activity = { top: main.scrollTop };
    render('title', 0);
  });
  open.prepend(icon('pulse'));
  open.title = usage.error ? 'Records unavailable' : usage.enabled === false ? 'Recording off' : activityPeriod(usage);
  return open;
}

function renderActivity(usage) {
  const head = subhead('Activity', 'Usage', backToPace);
  head.classList.add('cfg-activity-head');
  const { enabled, error } = usage;
  if (error) content.append(el('p', 'alert', error));
  activityCounts(usage);
  const keep = usage.keep_days || 90;
  const keeps = KEEP_DAYS.some(([days]) => days === keep) ? KEEP_DAYS
    : [...KEEP_DAYS, [keep, configCount(keep, 'day')]].sort((a, b) => a[0] - b[0]);
  const menu = select('keep-days', 'Keep the log for', keeps.map(([days, text]) => [String(days), text]), String(keep),
    days => save([{ op: 'set_usage_keep_days', days: Number(days) }]));
  const settings = group('cfg-section cfg-history', el('h3', '', 'Local history'),
    switchRow('keep-records', 'Keep a log', enabled, { op: 'set_usage_enabled', enabled: !enabled }));
  if (enabled) settings.append(switchRow('keep-texts', 'Include prompts and responses', !!usage.text,
    { op: 'set_usage_text', enabled: !usage.text }));
  settings.append(group('row ai-switch', el('h3', '', 'Keep for'),
    picker(null, keeps.find(([days]) => days === keep)[1], menu)),
    hint('Saved on this Mac without tokens' + (usage.db_bytes ? ' (' + sizeText(usage.db_bytes) + ')' : '') +
      '. Exports include model choices and any saved prompts and responses.'));
  const exporting = button('export-log', 'cfg-export', 'Export to Desktop', exportLog);
  const remove = removalButton('delete-records', 'Delete log', 'Delete all activity?',
    'Permanently delete the log on this Mac. You can’t undo this.', clearUsage);
  content.append(settings, group('cfg-log-actions', exporting, remove));
}

const KEEP_DAYS = [[7, '1 week'], [30, '30 days'], [90, '90 days'], [180, '6 months'], [365, '1 year']];

function sizeText(bytes) {
  const units = ['bytes', 'KB', 'MB', 'GB'];
  let size = bytes;
  let unit = 0;
  while (size >= 1000 && unit < units.length - 1) {
    size /= 1000;
    unit += 1;
  }
  return unit ? size.toFixed(1) + ' ' + units[unit] : bytes + ' bytes';
}

function exportLog() {
  return runChange(async () => {
    const path = await bridge.core.invoke('export_usage', {});
    return 'Saved to ' + path.split('/').slice(-2).join('/');
  }, { undoable: false, progress: 'Exporting…', focus: 'export-log' });
}

function pageTitle(page = at) {
  if (page.page === 'level') return label(page.tier);
  if (page.page === 'model') return page.original ? 'Edit model' : 'New model';
  if (page.page === 'pick') return tiers.includes(page.slot) ? 'Add to ' + label(page.slot)
    : page.slot === 'last_resort' ? 'Last resort' : page.slot === 'normal' ? 'Ask first' : 'Add to list';
  if (page.page === 'task' && !page.draft) return taskName(page.kind);
  if (page.page === 'rating') return label(page.rating) + ' jobs';
  return {
    home: 'Config', models: 'Models', suggestions: 'Add model', assigned: 'Assigned to',
    options: 'Model options', effort: 'Effort', settings: 'App settings', tasks: 'Tasks',
    task: 'Description', ratings: 'Difficulty', add: 'Add task', chooser: 'Pacer AI',
    advisor: 'Advisor', providers: 'Providers',
  }[page.page];
}

function configBackLabel() {
  const parent = trail.at(-1);
  if (!parent || ['options', 'effort', 'assigned'].includes(at.page)) return 'Back';
  if (parent.page === 'task') return 'Task';
  if (parent.page === 'suggestions') return 'Suggestions';
  return pageTitle(parent) || 'Back';
}

function subhead(name, text, goBack) {
  content.dataset.detail = 'true';
  const previous = button('back', 'link', text, goBack);
  previous.prepend(icon('back'));
  if (text !== 'Cancel' && text !== 'Back') previous.setAttribute('aria-label', 'Back to ' + text);
  const title = el('h2', '', name);
  title.dataset.key = 'title';
  title.tabIndex = -1;
  const head = group('row subhead config-head', previous, title);
  content.append(head);
  return head;
}

function renderConfig() {
  const config = snapshot.config;
  if (!config || config.error) {
    content.append(el('p', 'alert', config?.error || 'Configuration unavailable'), fileRow(config));
    return;
  }
  if (at.page === 'home') return renderHome(config);
  const editing = at.page === 'task' && at.draft;
  const head = subhead(pageTitle(), editing ? 'Cancel' : configBackLabel(), editing ? cancelDescription : back);
  const task = config.kinds.find(t => t.kind === at.kind);
  if (at.page === 'tasks') renderTasks(config, head);
  else if (at.page === 'add') {
    head.append(button('create', 'link', 'Create task', createTask));
    renderNewTask(config);
  } else if (at.page === 'level') renderLevel(config, at.tier, head);
  else if (at.page === 'models') renderModels(config, head);
  else if (at.page === 'suggestions') renderSuggestions(config, head);
  else if (at.page === 'model') renderModel(config, head);
  else if (at.page === 'pick') renderPicker(config, head);
  else if (at.page === 'options') renderModelOptions(config);
  else if (at.page === 'effort') renderEffort(config);
  else if (at.page === 'assigned') renderAssigned(config);
  else if (at.page === 'settings') renderAppSettings(config);
  else if (at.page === 'providers') renderProviders(config);
  else if (at.page === 'advisor') renderAdvisor(config);
  else if (at.page === 'chooser') renderChooser(config.chooser);
  else if (!task) content.append(el('p', 'empty', 'This task is no longer configured.'));
  else if (at.page === 'ratings') renderRatings(config, task);
  else if (at.page === 'rating') renderRating(config, task, at.rating);
  else {
    renderDescription(task, head);
    if (editing) return;
    renderQuestion(config, task);
    const count = exceptions(task).length;
    const ratingsRow = configRow('ratings', 'By difficulty', count ? configCount(count, 'override') : 'No overrides',
      '', () => openPage({ page: 'ratings', kind: task.kind }));
    ratingsRow.title = ratingSummary(config, task);
    content.append(group('cfg-section cfg-difficulty', ratingsRow));
    renderTaskRemoval(task);
  }
}

function showFeedback() {
  const box = $('#feedback');
  const undo = $('#undo');
  const text = messageView === view ? message : '';
  const failed = !!text && rejected;
  // Outside Config, only offer to undo the change just made here.
  undo.hidden = !snapshot?.config?.can_undo || (text && !showUndo) || (view !== 'config' && (!text || failed));
  undo.disabled = saving || !!at.created;
  $('#dismiss').hidden = !failed;
  $('#save-message').textContent = text || (undo.hidden ? '' : 'Last config change');
  box.classList.toggle('failed', failed);
  box.hidden = (view === 'pace' && !activity && !failed) || (!text && undo.hidden);
}

function feedback(text, failed = false, where = view, undoable = true) {
  message = text;
  rejected = failed;
  showUndo = undoable;
  messageView = where;
  showFeedback();
  resize();
}

// Keep edit errors with the control that submitted them across snapshots.
function controlFor(key) {
  return [...content.querySelectorAll('[data-key]')].find(node => node.dataset.key === key);
}

function editPage() {
  if (view === 'pace') return activity;
  return view === 'swarm' ? place : at;
}

function clearIssue(key) {
  if (!editPage().issue || (key && key !== editPage().issue.key)) return;
  const control = controlFor(editPage().issue.key);
  if (control) {
    const hint = control.closest('.task-field')?.querySelector('.field-hint');
    if (hint) control.setAttribute('aria-describedby', hint.id);
    else control.removeAttribute('aria-describedby');
  }
  delete editPage().issue;
  content.querySelector('.edit-error')?.remove();
  resize();
}

function showIssue() {
  const issue = editPage().issue;
  if (!issue) return;
  const control = controlFor(issue.key);
  const target = control?.closest('.task-field, .item, .task-row, .ai-switch, .choice, .line, .row, .subhead') || control;
  const error = fieldError(issue.message);
  error.classList.add('edit-error');
  error.id = 'edit-error';
  control?.setAttribute('aria-describedby', error.id);
  if (target) target.after(error);
  else content.prepend(error);
}

function revealControl() {
  const error = content.querySelector('.edit-error');
  const current = document.activeElement;
  const row = current?.closest('.item, .line, .task-row, .confirm-use, .removal');
  const target = error || row || (content.contains(current) && current);
  if (target) target.scrollIntoView({ block: 'nearest' });
}

function rejectHere(message, key = document.activeElement?.dataset.key) {
  editPage().issue = { key, message };
  render(key);
  revealControl();
}

// Stop and Resume must still work during a Swarm settings change.
function lockEditor() {
  const controls = view === 'swarm' ? 'select, .keywords button, .keywords input' : 'button, select, input, textarea';
  for (const control of content.querySelectorAll(controls)) control.disabled = true;
}

// The snapshot event may come after the answer to a command, or not cover all of it.
async function readLatest() {
  const current = snapshot;
  const latest = await Promise.resolve(bridge.core.invoke('snapshot')).catch(() => null);
  if (snapshot === current && latest) accept(latest);
}

// Sends the edits in order, or undoes the last one when there are none.
function save(edits, options) {
  if (!edits) return runChange(async () => { await bridge.core.invoke('undo_config'); }, {
    text: 'Undone',
    done: () => {
      while (at.kind && snapshot.config?.kinds && !snapshot.config.kinds.some(t => t.kind === at.kind)) leave();
    },
  });
  return runChange(async () => {
    for (const edit of edits) await bridge.core.invoke('edit_config', { edit });
  }, options);
}

function clearUsage() {
  const page = activity;
  return runChange(() => bridge.core.invoke('clear_usage', {}), {
    undoable: false, progress: 'Deleting…', text: 'Records deleted', focus: 'keep-records',
    done: () => { page.confirming = false; },
  });
}

// `done` may change the open page; `field` names the field a rejection belongs to.
async function runChange(run, { focus: nextFocus, top, field, errorKey, done, text = 'Saved',
  progress = 'Saving…', undoable = true } = {}) {
  if (saving) return;
  const focus = document.activeElement?.dataset.key;
  const from = at;
  const owner = editPage();
  delete owner.issue;
  const tab = view;
  let target = focus;
  let position;
  saving = true;
  lockEditor();
  feedback(progress, false, tab, undoable);
  try {
    const reply = await run();
    await readLatest(); // before accepting another edit
    done?.();
    target = nextFocus || (at === from ? focus : at.focus);
    position = at === from ? top : at.top;
    feedback(reply || text, false, tab, undoable);
  } catch (error) {
    if (field) {
      at.draft.error = { key: field, message: String(error) };
      target = field;
      position = 0;
      feedback('');
    } else if (errorKey || focus) {
      target = errorKey || focus;
      owner.issue = { key: target, message: String(error) };
      feedback('', false, tab);
    } else feedback(String(error), true, tab, undoable);
  } finally {
    saving = false;
    if (view !== tab) render(undefined);
    else {
      const ours = document.activeElement === document.body || content.contains(document.activeElement);
      render(ours ? target : undefined, position);
      if (ours) revealControl();
    }
  }
}

$('#undo').addEventListener('click', () => save());
$('#dismiss').addEventListener('click', () => feedback(''));

function render(focus = document.activeElement?.dataset.key, position = main.scrollTop) {
  const movedStar = view === 'pace' && focus?.startsWith('priority-')
    && shownPace?.status?.prioritized !== snapshot?.status?.prioritized;
  if (!snapshot?.usage) activity = null;
  const added = at.created && snapshot.config?.kinds?.find(t => !at.created.has(t.kind));
  if (added) {
    at = { page: 'task', kind: added.kind };
    if (view === 'config') {
      focus = 'title';
      position = 0;
    }
  }
  controls();
  showFeedback();
  if (snapshot) {
    const entry = document.activeElement?.closest('.picked')?.dataset.entry;
    content.replaceChildren();
    tick();
    if (view === 'pace') {
      shownPace = snapshot;
      renderPace();
    } else if (view === 'swarm') {
      shownSwarm = JSON.stringify(snapshot.swarm);
      renderSwarm();
    } else {
      shownConfig = settingsShown();
      renderConfig();
    }
    if (editPage()) showIssue();
    if (saving || (view === 'config' && at.created)) lockEditor();
    else if (focus) {
      const controls = [...content.querySelectorAll('[data-key]')];
      const named = key => controls.find(b => b.dataset.key === key && !b.disabled && !b.closest('[hidden]'));
      // Match the exact effort first. An external edit can replace it
      // while leaving the model and the focused action in the same list.
      const sameModel = () => entry && controls.find(b => !b.disabled && b.dataset.key.split('-')[0] === focus.split('-')[0]
        && b.closest('.picked')?.dataset.entry === entry);
      const target = named(focus) || sameModel() || (view === 'pace' ? named('keep-records') || named('back') || heirs(focus).map(named).find(Boolean)
        : view === 'swarm' ? heirs(focus).map(named).find(Boolean)
        : at.page === 'advisor' ? named('enable-advisor') || named('back')
        : named('new-model') || named('back'));
      (target || main).focus({ preventScroll: true });
    }
    main.scrollTop = position;
    if (movedStar) document.activeElement?.scrollIntoView({ block: 'nearest' });
  }
  resize();
}

function fieldActive() {
  return document.activeElement?.matches('#content input, #content textarea, #content select[data-open]');
}

function accept(data) {
  snapshot = { ...data, config: editorConfig(data?.config) };
  syncClock(snapshot.status?.now);
  // Leave native menus, a held button and in-progress text intact across periodic
  // readings. Defer other changes until the active control is finished.
  if (saving || pressed || !outdated() || fieldActive()) {
    tick();
    controls();
    showFeedback();
    if (view === 'swarm') updateTimes();
    resize();
  } else render();
}

// Shows what accept() held back.
function catchUp() {
  if (snapshot && !saving && !pressed && outdated() && !fieldActive()) render();
}

document.addEventListener('pointerdown', event => {
  pressed = !!event.target.closest('#content button');
});
for (const end of ['pointerup', 'pointercancel', 'blur']) {
  addEventListener(end, () => {
    if (!pressed) return;
    pressed = false;
    setTimeout(catchUp, 0); // after the click
  });
}

// The question how long to burn is not there any more the next time.
addEventListener('blur', () => {
  if (!choosingBurn || document.hasFocus()) return;
  choosingBurn = false;
  if (view === 'pace') render();
});

// The second half of a double click must not press what the first half put under it.
let lastClick;
content.addEventListener('click', event => {
  if (view === 'config' || !event.detail) return; // 0: from the keyboard
  const { timeStamp, clientX, clientY } = event;
  if (lastClick && timeStamp - lastClick.timeStamp < 400 &&
      Math.hypot(clientX - lastClick.clientX, clientY - lastClick.clientY) < 8) event.stopPropagation();
  lastClick = { timeStamp, clientX, clientY };
}, true);

// Captured blur, unlike focusout, also tells when the popup itself loses focus.
content.addEventListener('blur', () => {
  // A blur may be the pointer-down half of a click on Create or Save.
  // Let that action render the current snapshot without replacing its target.
  setTimeout(catchUp, 0);
}, true);

for (const tab of document.querySelectorAll('nav button')) {
  tab.addEventListener('click', () => {
    if (view === tab.id) return;
    $('#' + view).setAttribute('aria-pressed', 'false');
    view = tab.id;
    tab.setAttribute('aria-pressed', 'true');
    main.setAttribute('aria-label', tab.textContent);
    render(null, 0);
  });
}

// A click on the live card leads to its swarm.
function showSwarm(id) {
  if (view !== 'swarm') $('#swarm').click();
  if (snapshot?.swarm.swarms.some(s => s.id === id)) openSwarm(id);
}

// Measure unconstrained content even when the host clips the window to the screen.
function resize() {
  if (!bridge) return;
  const height = Math.ceil($('#panel').getBoundingClientRect().height -
    main.getBoundingClientRect().height + content.getBoundingClientRect().height);
  Promise.resolve(bridge.core.invoke('resize', { height })).catch(() => {});
}

function report(error) {
  const box = $('#error');
  box.hidden = !error;
  box.textContent = error ? String(error) : '';
  resize();
}

async function action(command, args) {
  try {
    if (!$('#error').hidden) report(null);
    await bridge.core.invoke(command, args);
  } catch (error) {
    report(error);
  }
}

function controls() {
  const busy = requesting || !!snapshot?.refreshing;
  // Disabling a keyboard-focused button would drop focus onto the document.
  refresh.disabled = busy && document.activeElement !== refresh;
  refresh.setAttribute('aria-disabled', String(busy));
  refresh.setAttribute('aria-busy', String(busy));
  refresh.title = busy ? 'Refreshing…' : 'Refresh usage';
  refresh.setAttribute('aria-label', refresh.title);
  login.disabled = changingLogin || typeof snapshot?.autostart !== 'boolean';
  login.setAttribute('aria-checked', String(!!snapshot?.autostart));
  const unread = !!snapshot?.swarm?.swarms?.some(s => s && isNew(s));
  $('#swarm').classList.toggle('unread', unread);
  $('#swarm').setAttribute('aria-label', unread ? 'Swarm, new result' : 'Swarm');
}

refresh.addEventListener('mousedown', event => {
  if (view === 'pace' && main.contains(document.activeElement)) event.preventDefault();
});
refresh.addEventListener('click', async () => {
  if (requesting || snapshot?.refreshing) return;
  requesting = true;
  controls();
  await action('refresh');
  requesting = false;
  controls();
});
login.addEventListener('click', async () => {
  changingLogin = true;
  controls();
  await action('set_autostart', { enabled: !snapshot.autostart });
  changingLogin = false;
  controls();
});
const update = $('#update');
let updating = false;
update.addEventListener('click', async () => {
  if (updating) return;
  updating = true;
  const say = text => { update.textContent = text; };
  update.setAttribute('aria-busy', 'true');
  say('Checking…');
  if (!$('#error').hidden) report(null);
  try {
    const version = await bridge.core.invoke('check_updates');
    if (version) {
      say('Updating to ' + version + '…');
      await bridge.core.invoke('install_update'); // ends with a restart
    }
    say('Up to date: ' + snapshot.version);
    setTimeout(() => { if (!updating) say('Check for updates'); }, 6000);
  } catch (error) {
    say('Check for updates');
    report(error);
  }
  update.removeAttribute('aria-busy');
  updating = false;
});
$('#quit').addEventListener('click', () => action('quit'));
document.addEventListener('keydown', event => {
  // Holding Enter must not also press what takes the place of a button.
  if (event.key === 'Enter' && event.repeat) event.preventDefault();
  if (event.key === 'Escape' && !event.isComposing) {
    event.preventDefault();
    if (editPage() && saving) return;
    if (view === 'pace' && activity) {
      if (activity.confirming) confirmRemoval(false);
      else backToPace();
      return;
    }
    if (view === 'swarm' ? swarmEscape() : view === 'pace' && closeRow()) return;
    if (view !== 'config') action('hide');
    else if (at.confirming) confirmRemoval(false);
    else if (at.page === 'task' && at.draft) cancelDescription();
    else if (at.allow) allowTasks(false);
    else if (at.page !== 'home') back();
    else action('hide');
  }
});

async function start() {
  if (!bridge) {
    content.replaceChildren(el('p', 'empty', 'Open Swarmyard from the menu bar to see usage.'));
    refresh.disabled = $('#quit').disabled = true;
    return;
  }
  try {
    await bridge.event.listen('snapshot', event => accept(event.payload));
    await bridge.event.listen('open-swarm', event => showSwarm(event.payload));
    await bridge.event.listen('open-setup', () => showSwarm(null));
  } catch (error) {
    report(error);
  }
  try {
    const initial = await bridge.core.invoke('snapshot');
    if (!snapshot) accept(initial);
  } catch (error) {
    if (!snapshot) accept({ error: String(error) });
  }
  setInterval(() => {
    if (!document.hidden && view === 'pace' && !activity && !pressed && snapshot?.status) render();
  }, 60000);
  setInterval(() => {
    if (document.hidden || view !== 'swarm' || !snapshot) return;
    tick();
    updateTimes();
  }, 5000);
}

start();
