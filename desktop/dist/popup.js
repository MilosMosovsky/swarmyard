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

// How a quota stands, decided in the app for the menu bar and this page alike.
function verdictOf(provider, quota, account) {
  return snapshot.verdicts?.find(v => v.provider === provider.provider && v.quota === quota?.quota
    && v.account === (account?.account || '')) || { heat: 'dim', trend: 'unknown' };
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

const quotaName = quota => quota.monthly ? 'Monthly' : label(quota.quota);

const usedText = account => finite(account?.used_pct) ? percent.format(account.used_pct) + '% used' : 'Usage unknown';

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

function orderedQuotas(provider) {
  const rank = q => q.quota === 'gemini' && provider.provider === 'antigravity' ? 0
    : q.quota === 'weekly' ? 1 : 2;
  return [...(provider.quotas || [])].sort((a, b) => rank(a) - rank(b));
}

function resetTime(time) {
  if (!finite(time)) return '';
  const stamp = el('time', 'usage-reset');
  stamp.dateTime = new Date(time).toISOString();
  stamp.title = resetDescription(time);
  stamp.setAttribute('aria-label', stamp.title);
  stamp.append(icon('reset'), el('strong', '', calendarDay(time)), el('span', '', clock.format(time)),
    el('span', 'usage-left', resetLabel(time)));
  return stamp;
}

function quotaReading(provider, quota, account) {
  const judged = verdictOf(provider, quota, account);
  const stale = provider.state !== 'fresh' || account?.stale;
  const reset = Date.parse(account?.resets_at);
  const used = account?.used_pct;
  const estimate = !stale && reset > now ? estimateOf(provider, quota, account) : null;
  const limit = Date.parse(estimate?.hits_limit_at);
  const stopped = Date.parse(quota?.stopped_until);
  const paused = stopped > now ? stopped : !stale && used >= 100 && reset > now ? reset : null;
  const risk = !stale && (!!paused || limit < reset || (reset > now && ['warm', 'hot'].includes(judged.heat)));
  const hours = (reset - now) / 3600000;
  const budget = !stale && hours > 2 && used < 100 ? (100 - used) / hours * 2 : null;
  const period = quota?.monthly ? 'Monthly' : ['weekly', 'gemini'].includes(quota?.quota) ? 'Weekly'
    : quota ? quotaName(quota) : '';
  return { provider, quota, account, judged, stale, reset, used, estimate, limit, paused, risk, budget, period };
}

function usagePlan(provider) {
  const [primary, ...extra] = orderedQuotas(provider).flatMap(quota =>
    accountsOf(quota).map(account => quotaReading(provider, quota, account)));
  // The weekly bar always describes its own window. The headline also
  // accounts for a short window that can interrupt the whole provider.
  const plan = primary || quotaReading(provider);
  const windows = [plan, ...extra.filter(p => p.quota.quota === 'five_hour' && !p.account?.inactive)];
  const pause = windows.filter(p => p.paused).sort((a, b) => b.paused - a.paused)[0];
  const warning = pause || windows.filter(p => p.risk)
    .sort((a, b) => (a.limit || Infinity) - (b.limit || Infinity))[0];
  return { ...plan, extra, warning };
}

function forecastText(plan) {
  const { stale, reset, paused, estimate, limit, risk, judged } = plan;
  if (plan.provider.usage_limited) {
    const age = plan.account && lastSeenText(plan.provider);
    return age ? 'Updated ' + (age === 'Just now' ? 'just now' : age) : 'Waiting for usage';
  }
  if (stale) return 'Forecast unavailable';
  if (paused) return 'Paused until ' + usageTime(paused);
  if (reset <= now) return 'Awaiting update';
  if (finite(limit) && limit < reset) {
    return limit <= now ? 'May be at limit' : 'May hit 100% ' + usageTime(limit);
  }
  if (estimate?.hits_limit_at === null) {
    const pct = estimate.projected_pct_at_reset;
    return finite(pct) && pct < 100 ? 'Est. ' + percent.format(pct) + '% used at reset' : 'Should last until reset';
  }
  if (risk && judged.trend === 'too_fast') return 'Ahead of pace';
  return 'No estimate yet';
}

function applyPaceColor(node, plan) {
  const used = finite(plan.used) ? plan.used : 0;
  const ahead = finite(plan.account?.ahead) ? plan.account.ahead : 0;
  const heat = Math.max((used - 80) * 5, plan.risk ? 40 + ahead * 1.5 : 0);
  node.classList.add('pace-color');
  node.style.setProperty('--heat', point(plan.stale ? 0 : heat));
}

function usageBar(plan, showTarget = false) {
  const { used, estimate, account } = plan;
  const track = el('span', 'usage-track');
  track.setAttribute('aria-hidden', 'true');
  applyPaceColor(track, plan);
  const fill = (name, value) => {
    if (!finite(value)) return;
    const bar = el('span', value >= 100 ? name + ' full' : name);
    bar.style.width = point(value);
    track.append(bar);
  };
  // A full bar would say that it runs out.
  if (estimate?.hits_limit_at || estimate?.projected_pct_at_reset < 100) fill('projected', estimate.projected_pct_at_reset);
  fill('actual', used);
  if (showTarget && finite(account?.line_pct)) {
    const mark = el('span', 'usage-target');
    mark.style.left = point(account.line_pct);
    track.append(mark);
  }
  return track;
}

function usageTone(plan) {
  return plan.stale ? ' is-stale' : plan.risk ? ' at-risk' : '';
}

function forecastLabel(plan) {
  const node = el('span', 'usage-forecast', forecastText(plan));
  const { estimate, limit, reset } = plan;
  if (finite(estimate?.pct_per_day)) {
    const basis = estimate.basis === 'last_24h' ? 'last 24 hours' : 'average since reset';
    node.title = estimate.pct_per_day.toFixed(1) + '% per day (' + basis + ')';
    if (limit > now && limit < reset) node.title += '. May run out ' + usageTime(limit);
  }
  return node;
}

function skyScene() {
  const hour = new Date(now).getHours();
  return hour >= 7 && hour < 18 ? 'day' : 'moon';
}

function usageHero(caption, headline, text, units = '', warning = false) {
  content.dataset.scene = skyScene();
  const value = group('usage-headline', el('strong', '', headline));
  if (units) value.append(el('span', '', units));
  return group('usage-hero', el('h2', warning ? 'usage-warning' : '', caption), value, el('p', '', text));
}

function lastReading(plan) {
  if (plan.provider.usage_limited && !plan.account) return label(plan.provider.provider) + ' has no reading yet';
  const time = Date.parse(plan.provider.reading_taken_at);
  return label(plan.provider.provider) + (finite(time) ? ' last updated ' + usageTime(time) : ' has no reading yet');
}

function delayedUsage(title, provider) {
  return usageHero(title, 'Update delayed', label(provider.provider) + ' asked us to wait. We’ll check again.');
}

function weeklyOutlook(plans, together, pending) {
  const stale = plans.find(p => p.stale);
  const title = 'AI access · next 7 days';
  if (pending || stale || plans.some(p => p.reset <= now)) {
    if (!pending && stale && plans.every(p => p.provider.usage_limited || (!p.stale && p.reset > now))) {
      return delayedUsage('AI access', stale.provider);
    }
    return usageHero('AI access', 'Partial data', stale ? lastReading(stale) : 'Waiting for updated usage.');
  }

  if (plans.length === 1) {
    const plan = plans[0].warning || plans[0];
    if (plan.paused || plan.limit < plan.reset) return detailOutlook(plans[0]);
    if (plan.estimate) return usageHero(title, 'On track', label(plan.provider.provider) + ' should last until reset');
  }
  if (plans.every(p => p.warning?.paused)) {
    const first = Math.min(...plans.map(p => p.warning.paused));
    return usageHero('All plans at their limit', 'No quota left', 'First plan back ' + calendarTime(first), '', true);
  }
  if (!together || together.providers.length !== plans.length) {
    return usageHero('AI access', 'Measuring pace', 'More readings needed for a forecast.');
  }

  const from = Date.parse(together.gap?.from);
  const until = Date.parse(together.gap?.until);
  const gap = finite(from) && until > now;
  const back = gap ? 'First plan back ' + calendarTime(until) : '';
  if (gap && from <= now) return usageHero('All plans at their limit', 'No quota left', back, '', true);

  if (together.provisional) {
    const available = plans.filter(p => !p.warning?.paused).length;
    return usageHero('AI access now', available + (available === 1 ? ' plan' : ' plans'),
      'Still measuring usage');
  }
  if (gap) {
    return usageHero('AI access may pause', usageTime(from), back, '', true);
  }
  const lasting = plans.filter(p => !p.warning?.paused && p.estimate && !(p.limit < p.reset));
  const summary = lasting.length === plans.length ? 'All plans should last until reset'
    : lasting.length === 1 ? label(lasting[0].provider.provider) + ' should last until reset'
    : lasting.length ? lasting.length + ' plans should last until reset' : 'Resets should keep you covered';
  return usageHero(title, 'On track', summary);
}

let outputPanel = null;
let popupVisible = document.hasFocus();
let outputWatch;

function outputProviders(data) {
  return ['codex', 'claude'].filter(id => finite(data?.[id]));
}

function outputTarget(data) {
  if (!data || data.partial || data.estimating) return null;
  let total = null;
  for (const id of outputProviders(data)) {
    const target = data.targets?.[id];
    // Never compare two providers' output with just one provider's budget.
    if (!finite(target) && (data.pace_tokens?.[id] ?? data[id]) > 0) return null;
    if (finite(target)) total = (total ?? 0) + target;
  }
  return total;
}

function shortTarget(value) {
  return '≈' + shortCount(value) + '/h';
}

function drawOutput(panel, data) {
  const sources = outputProviders(data);
  if (!sources.length) {
    panel.textContent = !data || data.partial ? 'Couldn’t read local output. Retrying…' :
      'No local Codex or Claude Code session logs found.';
    return;
  }
  const { minutes, partial } = data;
  const count = n => n.toLocaleString('en');
  const sum = minutes.reduce((a, b) => a + b, 0);
  const recent = minutes.at(-1);
  const provider = sources.length === 1 ? hosts[sources[0]].name + ' ' : '';
  const totals = group('output-totals',
    group('', el('strong', '', count(sum)), ' ' + provider + 'tokens in the last hour'),
    group('', el('strong', '', count(recent)), ' in the last minute'));
  const chart = svg('svg', { class: 'output-chart', viewBox: '0 0 360 36', 'aria-hidden': true });
  const peak = Math.max(1, ...minutes);
  minutes.forEach((value, i) => {
    const height = value ? Math.max(2, 36 * value / peak) : 1;
    const bar = svg('rect', { x: 6 * i + 1, y: 36 - height, width: 4, height, rx: 1.5 });
    if (!value) bar.classList.add('idle');
    const title = svg('title', {});
    title.textContent = count(value) + ' output tokens ' + (i === 59 ? 'in the last minute' : (60 - i) + '–' + (59 - i) + ' minutes ago');
    bar.append(title);
    chart.append(bar);
  });
  panel.replaceChildren(totals, chart);
  if (sources.length > 1) {
    const table = group('output-sources');
    table.append(el('span', '', 'Provider'), el('span', '', 'Last hour'), el('span', '', 'Est. target'));
    for (const id of sources) {
      const target = data.targets?.[id];
      table.append(group('name', providerLogo(id), hosts[id].name), el('strong', '', count(data[id])),
        el('strong', '', finite(target) ? shortTarget(target) : '—'));
    }
    panel.append(table);
  }
  const note = partial ? 'Partial count. Some session logs were unreadable.' :
    data.estimating ? 'Estimating your hourly target…' :
    finite(outputTarget(data)) ? 'The target spreads your remaining quota evenly until reset. Shorter limits may apply.' :
    sources.length === 1 ? 'No target available for this provider.' :
    'A combined target needs an estimate for each active provider.';
  panel.append(el('p', 'output-note', note));
}

function paintRate(toggle, data) {
  const available = finite(data?.per_hour) && outputProviders(data).length > 0;
  const rate = available ? data.per_hour : null;
  // On first launch the landscape stands on its own until there is output to show.
  toggle.hidden = !available && !outputPanel && toggle.closest('.usage-starting') !== null;
  const formatted = available ? (data.partial ? '≥' : '') + rate.toLocaleString('en') : data === undefined ? '…' : '—';
  const number = toggle.querySelector('.output-rate');
  const previous = number.textContent;
  if (previous !== formatted) {
    number.textContent = formatted;
    number.classList.toggle('long', formatted.length > 9);
    if (available && previous && !reduce.matches) {
      motion(number, { opacity: .8, transform: 'translateY(2px)' }, { opacity: 1, transform: 'none' }, 180);
    }
  }
  const target = available ? outputTarget(data) : null;
  const budget = toggle.querySelector('.output-target');
  budget.hidden = !finite(target);
  budget.textContent = finite(target) ? 'Target ' + shortTarget(target) : '';
  const reading = available ? formatted + ' tokens per hour' : data === undefined ? 'Reading local sessions' : 'No reading';
  const comparison = finite(target) ? ', estimated target ' + target.toLocaleString('en') + ' tokens per hour' : '';
  toggle.setAttribute('aria-label', 'Live output, three-hour average, ' + reading + comparison + (data?.partial ? ', partial count' : ''));
  const hint = (data?.partial ? 'Partial count. ' : '') +
    'Average output per hour over the last 3 hours of local Codex and Claude Code sessions, including idle time.' +
    (finite(target) ? ' The target estimates what you can average until reset if you keep doing similar work.' : '');
  if (toggle.title !== hint) toggle.title = hint;
}

function syncOutput() {
  // The first snapshot and focus can both precede the native shown listener.
  if (outputWatch === undefined && !popupVisible) {
    if (document.hasFocus()) popupVisible = true;
    else window.addEventListener('focus', popupShown, { once: true });
  }
  const toggle = $('.output-toggle');
  if (!popupVisible || document.hidden || !toggle) {
    clearInterval(outputWatch?.timer);
    outputWatch = null;
    return;
  }
  if (outputWatch) return;
  const watch = outputWatch = {};
  async function sample() {
    if (watch.pending) return;
    watch.pending = true;
    const data = await bridge.core.invoke('live_output').catch(() => null);
    if (watch !== outputWatch) return;
    watch.pending = false;
    paintRate($('.output-toggle'), data);
    watch.data = data;
    if (outputPanel) updateChart();
  }
  watch.timer = setInterval(sample, 1000);
  sample();
}

function updateChart() {
  const data = outputWatch?.data;
  if (data === undefined) return;
  // Leave the chart and its hovered bar in place when only the rate changed.
  const key = JSON.stringify([data?.codex, data?.claude, data?.minutes, outputTarget(data), data?.partial, data?.targets, data?.estimating]);
  if (outputWatch.chart === key) return;
  outputWatch.chart = key;
  drawOutput(outputPanel, data);
  resize();
}

function closeOutput() {
  if (outputWatch) outputWatch.chart = null;
  outputPanel?.remove();
  outputPanel = null;
}

function addOutlook(page, outlook) {
  const hero = outlook.matches('.usage-hero') ? outlook : outlook.querySelector('.usage-hero');
  hero.classList.add('interactive');
  const toggle = button('output', 'output-toggle', '', () => {
    if (outputPanel) closeOutput();
    else {
      outputPanel = group('live-output usage-divider', 'Reading local output…');
      outputPanel.id = 'live-output';
      outputPanel.setAttribute('role', 'region');
      outputPanel.setAttribute('aria-label', 'Local output tokens');
      outlook.after(outputPanel);
      updateChart();
      motion(outputPanel, { opacity: 0, transform: 'translateY(-4px)' }, { opacity: 1, transform: 'none' }, 160);
    }
    toggle.setAttribute('aria-expanded', String(!!outputPanel));
    resize();
  });
  toggle.setAttribute('aria-expanded', String(!!outputPanel));
  const units = el('span', 'output-units');
  units.append('tokens/h · 3h avg', icon('down'));
  toggle.append(group('output-readout', el('span', 'output-rate'), units, el('span', 'output-target')));
  hero.append(toggle);
  paintRate(toggle, outputWatch?.data);
  page.append(outlook);
  if (outputPanel) page.append(outputPanel);
}

let usageDetail = null;

function openProvider(plan) {
  usageDetail = { name: plan.provider.provider, top: main.scrollTop, focus: document.activeElement.dataset.key };
  render('title', 0);
}

function leaveProvider() {
  const { focus, top } = usageDetail;
  usageDetail = null;
  render(focus, top);
}

document.addEventListener('keydown', event => {
  if (view === 'pace' && usageDetail && !activity && event.key === 'Escape' && !event.isComposing
      && !document.querySelector('dialog[open]')) {
    event.preventDefault();
    event.stopPropagation();
    leaveProvider();
  }
}, true);

// A snapshot can replace the opener while the native dialog is still in the top layer.
let choosingBurn = false;

function usageDialog(title, type, fill) {
  const opener = document.activeElement;
  const key = opener.dataset.key;
  const dialog = el('dialog', 'usage-dialog ' + type);
  const close = () => dialog.close();
  const heading = el('h2', '', title);
  heading.id = 'usage-dialog-title';
  dialog.setAttribute('aria-labelledby', heading.id);
  const cancel = button('usage-cancel', 'usage-link', type === 'burn' ? 'Cancel' : 'Done', close);
  const head = group('usage-dialog-head', heading);
  if (type !== 'priority') head.append(cancel);
  if (type === 'burn') heading.prepend(flame());
  dialog.append(head);
  fill(dialog, close);
  dialog.addEventListener('keydown', event => {
    if (event.key === 'Escape') event.stopPropagation();
  });
  dismissOnBackdrop(dialog);
  dialog.addEventListener('close', () => {
    choosingBurn = false;
    dialog.remove();
    const current = [...content.querySelectorAll('[data-key]')].find(node => node.dataset.key === key);
    if (current && document.activeElement === document.body) current.focus({ preventScroll: true });
  });
  document.body.append(dialog);
  choosingBurn = type === 'burn';
  dialog.showModal();
  const anchor = opener.getBoundingClientRect();
  const height = dialog.offsetHeight;
  const below = anchor.bottom + 5;
  const top = type === 'burn' || below + height > innerHeight - 12 ? anchor.top - height - 19 : below;
  dialog.style.top = Math.max(12, Math.min(top, innerHeight - height - 12)) + 'px';
}

// Words for one plan or for several: the providers that are switched on.
function severalPlans() {
  return (snapshot.config?.providers || []).filter(p => p.enabled).length > 1;
}

function usageInfo(together) {
  usageDialog('Usage forecast', 'info', dialog => {
    dialog.append(el('p', '', 'The solid fill shows how much you’ve used. The lighter fill estimates how much more you’ll use before reset. Bars turn from gray toward red as you approach the limit or risk running out early. Hover over a provider for its forecast.'));
    dialog.append(el('p', '', 'The dot marks the current time. On five-hour and seven-day plans, the timeline runs from the estimated start to the scheduled reset. The countdown shows how much time is left.'));
    if (!together) return;
    const reset = Date.parse(together.next_reset);
    const several = severalPlans();
    dialog.append(el('h3', '', 'AI access'), el('p', '', several
      ? 'Each plan uses its own recent pace and reset time. We warn you if all plans may be out of quota at the same time.'
      : 'The forecast uses your recent pace and reset time. We warn you if your plan may run out before reset.'));
    if (several) dialog.append(el('p', '', 'If you switch providers, the forecast adjusts as new usage comes in.'));
    if (together.provisional) {
      dialog.append(el('p', '', (several ? 'Some plans have' : 'Your plan has') + ' little history. It’s too early to predict a gap in access.'));
    }
    if (reset > now) dialog.append(el('p', '', 'Next reset ' + calendarTime(reset)));
  });
}

function priorityPicker(choices) {
  const current = snapshot.status.prioritized || null;
  const trigger = button('priority-provider', 'usage-priority', 'Priority', () => {
    usageDialog('Provider priority', 'priority', (dialog, close) => {
      const ids = choices.map(p => p.provider);
      const hasLocal = ids.some(isLocal);
      dialog.append(el('p', '', hasLocal
        ? 'Send work to this provider first. Local models only take light, read-only work.'
        : 'Send new work to this provider first until it reaches your reserve.'));
      const list = group('usage-choices');
      ids.sort((a, b) => providers.indexOf(a) - providers.indexOf(b));
      for (const id of [null, ...ids]) {
        const name = id ? label(id) : 'Automatic';
        const option = button('priority-' + (id || 'auto'), '', name, () => {
          close();
          if (current !== id) action('set_priority', { provider: id });
        });
        if (providers.includes(id)) option.prepend(providerLogo(id));
        option.setAttribute('aria-pressed', String(current === id));
        if (current === id) {
          option.autofocus = true;
          option.append(icon('check'));
        }
        list.append(option);
      }
      list.addEventListener('keydown', event => {
        const index = [...list.children].indexOf(event.target);
        const n = list.childElementCount;
        const next = { ArrowUp: (index + n - 1) % n, ArrowDown: (index + 1) % n, Home: 0, End: n - 1 }[event.key];
        if (next === undefined) return;
        event.preventDefault();
        list.children[next].focus();
      });
      dialog.append(list);
    });
  });
  trigger.setAttribute('aria-haspopup', 'dialog');
  trigger.append(el('strong', current ? 'chosen-provider' : '', current ? label(current) : 'Automatic'), icon('down'));
  return trigger;
}

function usageHeading(plans, together, period) {
  const info = button('usage-info', 'usage-info', '', () => usageInfo(together));
  info.setAttribute('aria-label', 'About the usage forecast');
  info.setAttribute('aria-haspopup', 'dialog');
  const symbol = svg('svg', { class: 'glyph', viewBox: '0 0 16 16', 'aria-hidden': true });
  symbol.append(svg('circle', { cx: 8, cy: 8, r: 7 }), svg('path', { d: 'M8 7v5M8 4v.4' }));
  info.append(symbol);
  return group('usage-heading', el('h2', '', period ? period + ' usage' : 'Usage'), info,
    plans.length > 1 || snapshot.status.prioritized ? priorityPicker(plans) : '');
}

let resetPanelOpen;
const resetHelpOpen = new Set();

function resetBalance(provider) {
  const list = provider.credits || [];
  const seen = new Set();
  const credits = list.filter(c => {
    if (c?.status !== 'available' || !(Date.parse(c.expires_at) > now)) return false;
    if (c.id && seen.has(c.id)) return false;
    if (c.id) seen.add(c.id);
    return true;
  }).sort((a, b) => Date.parse(a.expires_at) - Date.parse(b.expires_at));
  const fallback = Number.isSafeInteger(provider.available_credits) ? Math.max(0, provider.available_credits) : 0;
  const count = list.length ? credits.length : fallback;
  const accounts = (provider.quotas || []).flatMap(q => q.accounts || []).filter(a => !a.inactive);
  const stale = provider.state !== 'fresh' || (accounts.length > 0 && accounts.every(a => a.stale));
  return { credits, count, stale, first: Date.parse(credits[0]?.expires_at) };
}

function timeLeft(ms) {
  return span(Math.ceil(ms / 60000) * 60000);
}

function lastSeenText(provider) {
  const taken = Date.parse(provider.reading_taken_at);
  return finite(taken) ? ago(taken) : '';
}

function providerAdvice(provider, balance = resetBalance(provider), primary = usagePlan(provider)) {
  if (balance.stale || !balance.count) return [];
  const windows = [primary, ...primary.extra].filter(p =>
    !p.stale && p.account && !p.account.inactive && p.quota.quota !== 'five_hour' && p.reset > now);
  const advice = [];
  for (const item of snapshot.status?.reset_advice || []) {
    if (item.provider !== provider.provider) continue;
    if (item.credit_expires_at && !(Date.parse(item.credit_expires_at) > now)) continue;
    if (item.credit_id && !balance.credits.some(c => c.id === item.credit_id)) continue;
    // A provider can have several accounts. Advice belongs to one reading.
    const plan = windows.find(p => p.reset === Date.parse(item.resets_at) && p.used === item.used_pct);
    if (plan) advice.push({ ...item, plan });
  }
  return advice;
}

function bankNotice() {
  const tab = $('#pace');
  const count = (snapshot?.status?.providers || []).reduce((sum, provider) => {
    const balance = resetBalance(provider);
    return balance.stale ? sum : sum + balance.count;
  }, 0);
  if (view !== 'pace' && count) {
    tab.dataset.banked = count;
    tab.title = 'Usage, ' + count + (count === 1 ? ' banked reset' : ' banked resets');
    tab.setAttribute('aria-label', tab.title);
  } else {
    delete tab.dataset.banked;
    tab.removeAttribute('aria-label');
    tab.removeAttribute('title');
  }
}

function creditMedallion(many) {
  const art = el('span', 'bank-art');
  art.setAttribute('aria-hidden', 'true');
  const mark = svg('svg', { width: 48, height: 48, viewBox: '0 0 48 48', fill: 'none' });
  const defs = svg('defs', {});
  const rim = svg('linearGradient', { id: 'bank-rim', x1: '.2', y1: '0', x2: '.8', y2: '1' });
  rim.append(
    svg('stop', { 'stop-color': '#fff5c3' }),
    svg('stop', { offset: '.46', 'stop-color': '#ffcd75' }),
    svg('stop', { offset: '1', 'stop-color': '#ac6429' }),
  );
  const foil = svg('radialGradient', { id: 'bank-foil', cx: '.35', cy: '.1', r: '1' });
  foil.append(
    svg('stop', { 'stop-color': '#ffe2a1' }),
    svg('stop', { offset: '.58', 'stop-color': '#eaa154' }),
    svg('stop', { offset: '1', 'stop-color': '#b6662e' }),
  );
  defs.append(rim, foil);
  mark.append(defs);
  if (many) {
    mark.append(
      svg('circle', { cx: 27, cy: 27, r: 15, stroke: '#e9a34e', 'stroke-width': 1.5, fill: '#844b23' }),
      svg('circle', { cx: 27, cy: 27, r: 12, stroke: '#bc7936' }),
    );
  }
  mark.append(
    svg('circle', { cx: 21, cy: 23, r: 16.5, fill: '#4a281b' }),
    svg('circle', { cx: 21, cy: 22, r: 16, fill: 'url(#bank-rim)' }),
    svg('circle', { cx: 21, cy: 22, r: 13.5, fill: 'url(#bank-foil)', stroke: '#a4632b', 'stroke-width': 1 }),
    svg('path', {
      d: 'M14.4 21a7 7 0 1 1 1 5m-1-10v5h5',
      stroke: '#683713', 'stroke-width': 2.35, 'stroke-linecap': 'round', 'stroke-linejoin': 'round',
    }),
    svg('path', { d: 'M37 1Q37.6 7.3 43.5 8Q37.6 8.6 37 15Q36.4 8.6 30.5 8Q36.4 7.3 37 1Z', fill: '#fff0b0' }),
  );
  art.append(mark);
  return art;
}

function bankExplain({ provider, plan, count, stale, first, redeem }) {
  if (stale) {
    return 'Refresh Usage to check if ' + (count > 1 ? 'these credits are' : 'this credit is') + ' still available.';
  }
  const periodText = plan.period ? plan.period.toLowerCase() + ' quota' : 'quota';
  const reset = plan.reset;
  if (redeem && finite(reset) && reset > now) {
    const usage = finite(plan.account?.used_pct)
      ? label(provider.provider) + ' is at ' + percent.format(plan.account.used_pct) + '%. ' : '';
    if (finite(first) && first < reset) {
      return usage + (count > 1 ? 'The first credit' : 'This credit')
        + ' expires before your ' + periodText + ' resets in ' + timeLeft(reset - now) + '.';
    }
    return usage + 'Your ' + periodText + ' resets in ' + timeLeft(reset - now) + '.';
  }
  if (finite(reset) && reset > now) {
    return 'Your ' + periodText + ' resets in ' + timeLeft(reset - now) + '.';
  }
  if (finite(reset)) return 'Your ' + periodText + ' reset is due.';
  return count + (count === 1 ? ' reset credit' : ' reset credits') + ' available.';
}

function bankHelp(provider, advice, named = false) {
  const id = provider.provider;
  const helpText = advice.kind === 'redeem' && advice.command && !advice.command.includes('--credit')
    ? 'In Terminal, run ' + advice.command + '. This spends a credit only if Swarmyard still recommends a reset after checking your usage.'
    : advice.message;
  if (!helpText) return [];
  const open = resetHelpOpen.has(id);
  const help = el('p', 'bank-help', helpText);
  help.id = 'bank-help-' + id;
  help.hidden = !open;
  const title = advice.kind === 'expiry'
    ? (named ? label(id) + ' expiry details' : 'Expiry details')
    : (named ? 'How to use a ' + label(id) + ' reset' : 'How to use a reset');
  const how = button('bank-how-' + id, 'bank-how', title, () => {
      const next = help.hidden;
      help.hidden = !next;
      if (next) resetHelpOpen.add(id);
      else resetHelpOpen.delete(id);
      how.setAttribute('aria-expanded', String(next));
      resize();
    });
  how.setAttribute('aria-expanded', String(open));
  how.setAttribute('aria-controls', help.id);
  how.append(icon('next'));
  return [how, help];
}

function bankProviderRow(entry) {
  const { provider, plan, credits: available, count, stale, first } = entry;
  const key = provider.provider;
  const title = group('bank-identity', providerLogo(key, true), el('strong', '', label(key)));
  if (!stale && finite(plan.account?.used_pct)) title.append(el('span', '', usedText(plan.account)));
  else if (stale) title.append(el('span', '', 'Last seen'));
  const which = group('bank-which', title);
  if (stale) {
    const seen = lastSeenText(provider);
    which.append(el('span', 'bank-normal', seen ? 'Updated ' + seen : 'Refresh Usage to check'));
  } else if (finite(plan.reset)) {
    which.append(el('span', 'bank-normal', plan.reset > now
      ? 'Quota resets in ' + timeLeft(plan.reset - now) : 'Quota reset due'));
  } else if (count > 1) {
    which.append(el('span', 'bank-normal', count + ' credits available'));
  }
  const deadline = group('bank-deadline');
  if (available.length) {
    deadline.append(el('strong', '', stale ? 'Last known expiry' : 'Expires in ' + timeLeft(first - now)));
    for (let i = 0; i < available.length; i++) {
      const time = Date.parse(available[i].expires_at);
      const text = available.length > 1 ? 'Reset ' + (i + 1) + ' · ' + calendarTime(time) : calendarTime(time);
      deadline.append(el('span', '', text));
    }
  } else {
    deadline.append(el('strong', '', 'Expiry unknown'),
      el('span', '', count + (count === 1 ? ' credit' : ' credits')));
  }
  return group('bank-provider', which, deadline);
}

function banked(plans) {
  const banks = [];
  for (const primary of plans) {
    const { provider } = primary;
    if (provider.state === 'unavailable') continue;
    const balance = resetBalance(provider);
    if (!balance.count) continue;
    const advice = providerAdvice(provider, balance, primary);
    const redeem = advice.find(a => a.kind === 'redeem');
    const reading = redeem || advice.find(a => a.kind === 'expiry');
    banks.push({ ...balance, provider, plan: reading?.plan || primary, redeem, reading });
  }
  banks.sort((a, b) => Number(a.stale) - Number(b.stale)
    || (finite(a.first) ? a.first : Infinity) - (finite(b.first) ? b.first : Infinity));

  const advised = banks.filter(b => b.reading);
  const activeHelp = new Set(advised.map(b => b.provider.provider));
  for (const id of resetHelpOpen) {
    if (!activeHelp.has(id)) resetHelpOpen.delete(id);
  }
  if (!banks.length) {
    resetPanelOpen = undefined;
    return null;
  }

  const lead = banks[0];
  const { provider, credits: available, count, stale, first, redeem } = lead;
  // Unverified balances are shown separately in the expanded list.
  const counted = banks.filter(b => b.stale === stale);
  const total = counted.reduce((sum, b) => sum + b.count, 0);
  const multi = banks.length > 1;
  const soon = !stale && finite(first) && first - now < 48 * 3600000;
  const expanded = resetPanelOpen ?? (!stale && !!redeem && finite(first) && first - now <= 3600000);

  const container = group('bank-wrap');
  const panel = group('bank' + (stale ? ' stale' : soon ? ' urgent' : '') + (multi ? ' multiple' : ''));
  const details = group('bank-fold' + (expanded ? ' open' : ''));
  details.inert = !expanded;
  details.id = 'bank-details';
  const toggle = button('bank', 'bank-toggle', '', () => {
    resetPanelOpen = details.inert;
    toggle.setAttribute('aria-expanded', String(resetPanelOpen));
    details.classList.toggle('open', resetPanelOpen);
    details.inert = !resetPanelOpen;
    resize();
  });
  toggle.setAttribute('aria-expanded', String(expanded));
  toggle.setAttribute('aria-controls', details.id);

  const heading = el('strong', 'bank-title', total + (total === 1 ? ' banked reset' : ' banked resets'));
  const caption = group('bank-caption');
  for (const b of counted) {
    const key = b.provider.provider;
    caption.append(providerLogo(key, true), el('span', '', label(key)));
  }
  if (counted.length < banks.length) caption.append(el('span', '', '· Check other balances'));
  const badge = el('span', 'bank-exp', stale ? 'Last seen'
    : !finite(first) ? 'Expiry unknown'
    : multi ? label(provider.provider) + ' expires in'
    : total > 1 ? 'First expires in' : 'Expires in');
  if (stale) {
    const seen = lastSeenText(provider);
    if (seen) badge.append(el('b', '', seen));
  } else if (finite(first)) {
    badge.append(el('b', '', timeLeft(first - now)));
  }
  toggle.append(creditMedallion(total > 1), group('bank-copy', heading, caption), badge, icon('down'));

  details.addEventListener('transitionend', event => {
    if (event.target === details && event.propertyName === 'grid-template-rows') resize();
  });
  const inner = group('bank-inner');
  if (multi) {
    for (const b of banks) inner.append(bankProviderRow(b));
  } else {
    inner.append(el('p', 'bank-explain', bankExplain(lead)));
    for (let i = 0; i < available.length; i++) {
      const time = Date.parse(available[i].expires_at);
      const caption = stale ? 'Last known expiry' : count > 1 ? 'Reset ' + (i + 1) : 'Expires';
      inner.append(group('bank-date', el('span', '', caption), el('strong', '', calendarTime(time))));
    }
    if (!available.length) {
      inner.append(el('p', 'bank-explain', label(provider.provider) + ' hasn’t provided expiry dates.'));
    }
  }
  for (const b of advised) inner.append(...bankHelp(b.provider, b.reading, multi));

  const body = group('bank-body', inner);
  body.tabIndex = 0;
  body.setAttribute('role', 'region');
  body.setAttribute('aria-label', 'Reset expiry dates');
  details.append(body);
  panel.append(toggle, details);
  container.append(panel);
  return container;
}

function credits(provider) {
  const { credits: available, count: n, stale } = resetBalance(provider);
  if (!(n > 0)) return '';
  const count = n + (n === 1 ? ' free reset' : ' free resets');
  const trigger = button('credits-' + provider.provider, 'usage-credits', count, () => {
    usageDialog(label(provider.provider) + ' resets', 'info', dialog => {
      dialog.append(el('p', '', stale ? count + ' last seen. Refresh Usage to check.' : count + ' available.'));
      for (const credit of available) {
        const time = Date.parse(credit.expires_at);
        dialog.append(el('p', '', (stale ? 'Last known expiry ' : 'Expires ') + calendarTime(time)));
      }
      if (!available.length) {
        dialog.append(el('p', '', label(provider.provider) + ' hasn’t provided expiry dates.'));
      }
      dialog.append(...resetAdvice(provider));
    });
  });
  trigger.setAttribute('aria-haspopup', 'dialog');
  trigger.prepend(icon('credit'));
  trigger.append(el('span', '', stale ? 'Last seen'
    : available.length ? (n === 1 ? 'Expires ' : 'First expires ') + usageTime(Date.parse(available[0].expires_at)) : ''),
    icon('next'));
  return trigger;
}

function resetAdvice(provider) {
  return providerAdvice(provider).map(advice => {
    const block = group('advice', el('strong', '', 'Reset advice'), el('p', '', advice.message));
    if (advice.command && !advice.message?.includes(advice.command)) {
      block.append(el('p', '', advice.command));
    }
    return block;
  });
}

function burnPicker() {
  usageDialog(severalPlans() ? 'Burn for all providers' : 'Burn', 'burn', (dialog, close) => {
    const times = [['1 hour', 60], ['4 hours', 240], ['24 hours', 1440]];
    const reset = Date.parse(snapshot.together?.next_reset);
    if (reset - now > 60000 && reset - now <= 48 * 3600000) times.push(['Until reset ' + usageTime(reset), null]);
    const options = times.map(([text, duration], index) => button('burn-' + index, 'burn-button', text, () => {
      close();
      tick();
      const minutes = duration ?? Math.floor((reset - now) / 60000);
      if (minutes > 0) action('set_mode', { mode: 'burn', minutes });
      else report('The reset has passed. Choose another Burn duration.');
    }));
    dialog.append(el('p', '', 'Stronger models and larger swarms use quota faster.'), group('usage-durations', ...options));
  });
}

function modePicker({ all, home, active }) {
  const left = burnLeft(snapshot.modes);
  const on = active?.mode === 'burn' && !left ? home : active?.mode || home;
  const bar = group('usage-options', ...all.map(({ id, name, about }, index) => {
    const burn = id === 'burn';
    const option = button('mode-' + id, burn ? 'usage-burn' : '', name, () => {
      if (burn) return left || burnPicker();
      if (id !== on) action('set_mode', { mode: id, minutes: null });
    });
    if (burn && !left) option.setAttribute('aria-haspopup', 'dialog');
    option.setAttribute('aria-pressed', String(id === on));
    option.title = id === home ? 'Closest to your own settings' : about;
    option.prepend(burn ? flame() : strength(tiers[index]));
    return option;
  }));
  const title = severalPlans() ? 'Mode for all providers' : 'Mode';
  bar.setAttribute('role', 'group');
  bar.setAttribute('aria-label', title);
  const node = group('usage-modes');
  if (usageDetail || left) {
    const line = group('usage-mode-head', el('strong', '', title));
    if (left) line.append(el('span', '', 'Ends ' + usageTime(Date.parse(active.until))),
      button('burn-more', 'usage-link', '+1 hour', () => action('extend_burn')),
      button('burn-off', 'usage-link', 'Turn off', () => action('end_mode')));
    node.append(line);
  }
  node.append(bar);
  if (active && on !== home && !left) {
    const order = id => all.findIndex(mode => mode.id === id);
    const summary = order(on) < order(home) ? 'Saving for now' : 'Using more for now';
    node.append(el('p', '', summary + '. Your setting is ' + all[order(home)]?.name + '.'));
  }
  return node;
}

function usageRefresh(key) {
  const b = button(key, 'usage-refresh', '', () => refresh.click());
  const busy = requesting || !!snapshot.refreshing;
  b.title = busy ? 'Refreshing…' : 'Refresh usage';
  b.setAttribute('aria-label', b.title);
  b.setAttribute('aria-busy', String(busy));
  b.setAttribute('aria-disabled', String(busy));
  b.append(refresh.querySelector('svg').cloneNode(true));
  return b;
}

function providerNotes(plan) {
  const { provider, quota } = plan;
  const notes = [];
  if (!provider.usage_limited && (provider.state !== 'fresh' || provider.reason)) {
    const state = provider.state === 'unavailable' ? 'Unavailable' : provider.state === 'stale' ? 'Stale reading' : 'Reading failed';
    if (provider.reason || provider.state !== 'stale') notes.push(el('p', 'alert', state + (provider.reason ? '. ' + provider.reason : '')));
  } else if (!quota && !provider.usage_limited) notes.push(el('p', 'usage-note', 'No usage data yet'));
  if (snapshot.status.prioritized === provider.provider) {
    const message = { unavailable: 'Priority paused', spent: 'Priority paused until quota resets' }[snapshot.status.priority_state];
    if (message) notes.push(el('p', 'usage-note', message));
  }
  return notes;
}

function held(plan) {
  const { provider, quota, paused } = plan;
  const free = Date.parse(quota?.free_at);
  if (paused) return el('p', 'usage-note', 'Paused until ' + usageTime(paused));
  if (snapshot.status.prioritized === provider.provider || !quota?.depleted || free <= now) return '';
  const several = severalPlans();
  const state = several ? 'Other plans preferred' : 'Ahead of pace';
  const note = el('p', 'usage-note', state + (finite(free) ? ' until ' + usageTime(free) : ' for now'));
  note.title = several ? 'This plan is ahead of pace. Swarmyard favors other plans for new tasks when possible.'
    : 'Your usage is faster than the plan allows.';
  return note;
}

function accountText({ account }) {
  if (!account) return '';
  const state = account.inactive ? 'Inactive' : account.stale ? 'Stale' : 'Active';
  return account.account ? account.account + ' (' + state + ')' : account.inactive ? state : '';
}

function furtherLimits(plan, detail) {
  const rows = [];
  const seen = new Set([plan.quota]);
  for (const other of plan.extra) {
    const { quota, account, reset, risk } = other;
    const pause = seen.has(quota) ? '' : held(other);
    seen.add(quota);
    if (!detail && !pause && (!risk || account?.inactive)) continue;
    const name = quotaName(quota) + ' limit';
    const row = group('usage-limit' + usageTone(other),
      group('usage-line', el('strong', '', name), el('span', 'usage-used', usedText(account)), resetTime(reset)),
      usageBar(other));
    if (accountText(other)) row.prepend(el('p', '', accountText(other)));
    if (!other.paused && (risk || other.stale || other.estimate)) {
      row.append(group('usage-meta', forecastLabel(other), paceTarget(other)));
    } else if (finite(account?.line_pct)) {
      row.title = paceTarget(other).textContent;
    }
    row.append(pause);
    rows.push(row);
  }
  return rows;
}

// The snapshot gives the next reset, not the previous one. Only draw a
// ruler for fixed windows whose inferred start is already in the past.
function resetWindow({ quota, reset, stale }) {
  if (stale || !quota || quota.monthly || !finite(reset) || reset <= now) return null;
  const hours = quota.quota === 'five_hour' ? 5 : ['weekly', 'gemini'].includes(quota.quota) ? 168 : 0;
  const start = reset - hours * 3600000;
  if (!hours || start > now) return null;
  return { start, reset, units: hours === 5 ? 5 : 7, position: (now - start) / (reset - start) };
}

function resetScale({ start, reset, units, position }) {
  const scale = el('span', 'window-scale');
  const rail = el('span', 'window-rail');
  rail.style.setProperty('--pos', point(position * 100));
  rail.title = 'Now ' + calendarTime(now);
  rail.setAttribute('aria-hidden', 'true');
  for (let i = 1; i <= units; i++) {
    const tick = el('i', 'unit');
    tick.style.left = 'calc(' + point(i * 100 / units) + ' - 1px)';
    rail.append(tick);
  }
  rail.append(el('i', 'marker'));
  const stamp = time => (units === 7 || new Date(time).toDateString() !== new Date(now).toDateString()
    ? date.format(time) + ' ' : '') + clock.format(time);
  const from = el('span', 'edge-start', stamp(start));
  from.title = 'Estimated start ' + calendarTime(start);
  from.setAttribute('aria-label', from.title);
  const to = el('time', 'edge-end', stamp(reset));
  to.dateTime = new Date(reset).toISOString();
  to.title = resetDescription(reset);
  to.setAttribute('aria-label', to.title);
  const left = el('span', 'duration-text', timeLeft(reset - now) + ' left');
  scale.append(rail, group('window-stamps', from, left, to));
  return scale;
}

function usageRow(plan, period) {
  const { provider, account, reset, stale } = plan;
  const id = provider.provider;
  const row = button('provider-' + id, 'usage-provider' + usageTone(plan), '', () => openProvider(plan));
  const title = el('span', 'usage-line');
  const ruler = resetWindow(plan);
  if (providers.includes(id)) {
    const logo = providerLogo(id, true);
    applyPaceColor(logo, plan);
    title.append(logo);
  }
  title.append(el('strong', '', label(id)));
  if (provider.monitor_only) title.append(el('small', '', 'Monitor only'));
  if (ruler) {
    title.append(el('small', 'window-duration', ruler.units === 5 ? '5h' : '7d'));
    if (plan.paused) {
      const pause = el('span', 'window-paused');
      pause.setAttribute('role', 'img');
      pause.setAttribute('aria-label', forecastText(plan));
      title.append(pause);
    }
  } else if (plan.period && period !== plan.period) {
    title.append(el('small', '', plan.period));
  }
  title.append(el('strong', 'usage-used', usedText(account)));
  if (!stale) title.append(icon('next'));
  row.append(title, usageBar(plan));
  const hold = plan.paused ? '' : held(plan);
  if (ruler) {
    row.append(resetScale(ruler));
    row.title = [forecastText(plan), hold?.textContent].filter(Boolean).join('. ');
    row.setAttribute('aria-description', row.title);
  } else {
    row.append(group('usage-meta', forecastLabel(plan), resetTime(reset)));
  }
  const box = group('usage-plan usage-divider', row);
  if (stale) box.append(usageRefresh('retry-' + id));
  box.append(...providerNotes(plan), ruler ? '' : hold, ...furtherLimits(plan, false));
  return box;
}

function detailHeader({ provider }) {
  const back = button('back', 'usage-link', 'Usage', leaveProvider);
  back.prepend(icon('back'));
  const title = providerName(provider.provider, 'h2');
  title.dataset.key = 'title';
  title.tabIndex = -1;
  return group('usage-back', back, title, usageRefresh('usage-refresh'));
}

function detailOutlook(plan) {
  const { provider, risk, paused, stale, limit, period, reset, budget } = plan.warning || plan;
  const name = label(provider.provider);
  const renewal = finite(reset) ? resetDescription(reset) : lastReading(plan);
  if (provider.usage_limited) return delayedUsage('Usage outlook', provider);
  if (stale) return usageHero('Usage outlook', 'Partial data', lastReading(plan));
  if (paused) return usageHero(period + ' limit reached', 'Paused', name + ' resumes ' + usageTime(paused), '', true);
  if (limit > now && limit < reset) {
    return usageHero(period + ' quota may run out', usageTime(limit), renewal, '', true);
  }
  if (risk) return usageHero(period + ' usage', finite(limit) ? 'Limit likely' : 'Ahead of pace', renewal, '', true);
  if (budget && plan.estimate && reset - now >= 86400000) {
    return usageHero('Daily budget until reset', (budget * 12).toFixed(1) + '%', renewal, 'of ' + period.toLowerCase() + ' quota');
  }
  return usageHero(period + ' usage', plan.estimate ? 'On track' : 'No forecast yet', renewal);
}

function paceTarget(plan) {
  const target = plan.account?.line_pct;
  if (!finite(target)) return '';
  const node = el('span', 'usage-pace', 'Pace target ' + percent.format(target) + '%');
  const { trend, off } = plan.judged;
  const amount = Math.abs(off) < .5 ? '<1' : percent.format(Math.abs(off));
  const verdict = {
    to_spare: amount + '% to spare',
    on_track: 'On track',
    too_fast: amount + '% too fast',
    faster: 'Faster lately',
    slower: 'Slower lately',
  }[trend];
  node.title = 'Share of the quota used by now at an even pace';
  if (!plan.stale && verdict && finite(off)) {
    node.title += '. ' + verdict;
    node.setAttribute('aria-description', verdict);
  }
  return node;
}

function detailUsage(plan) {
  const { account, period, provider } = plan;
  const section = group('usage-detail usage-divider' + usageTone(plan),
    group('usage-line', el('h2', '', (period || label(provider.provider)) + ' usage'),
      el('strong', 'usage-used', usedText(account))));
  if (provider.monitor_only) section.append(el('p', 'usage-note',
    'Swarmyard tracks ' + label(provider.provider) + ' usage here. It sends tasks to other apps.'));
  if (accountText(plan)) section.append(el('p', '', accountText(plan)));
  if (account) {
    const target = paceTarget(plan);
    const predicted = plan.limit > now && plan.limit < plan.reset;
    const rate = plan.estimate?.pct_per_day;
    const daily = predicted && plan.reset - now >= 86400000;
    const basis = plan.estimate?.basis === 'window_average' ? 'Since reset' : 'Last 24h';
    const outlook = daily && finite(rate)
      ? el('span', 'usage-forecast', basis + ' · ' + rate.toFixed(1) + '% per day') : forecastLabel(plan);
    section.append(usageBar(plan, true), group('usage-meta', target, outlook));
    if (daily && plan.budget) {
      section.append(el('p', 'usage-note', 'To last until reset, average ' +
        (plan.budget * 12).toFixed(1) + '% of this quota a day.'));
    }
    if (plan.paused || plan.stale || plan.extra.includes(plan.warning)) {
      section.append(resetTime(plan.reset));
    }
  }
  section.append(...providerNotes(plan), plan.paused ? '' : held(plan));
  return section;
}

// The newest bucket ends at the provider's reading, not at the current clock.
function usageHistory(plan, plans) {
  const steps = plan.estimate?.recent || [];
  const taken = Date.parse(plan.provider.reading_taken_at);
  if (steps.filter(finite).length < 2) return '';
  const { budget, period } = plan;
  const top = Math.max(3, budget || 0, ...plans.flatMap(p => p.estimate?.recent || []).filter(finite));
  const total = steps.reduce((sum, n) => sum + (n ?? 0), 0);
  const chart = group('usage-chart');
  chart.setAttribute('role', 'group');
  chart.setAttribute('aria-label', 'Quota used every two hours');
  const end = finite(taken) ? taken : null;
  const time = i => end - (steps.length - i) * 7200000;
  const axisLabel = i => {
    if (!end) return i === steps.length ? 'Last reading' : (steps.length - i) * 2 + ' h ago';
    return i === 0 || i === steps.length ? usageTime(time(i)) : clock.format(time(i));
  };
  const axis = group('usage-axis', ...[0, steps.length / 2, steps.length].map(i => el('span', '', axisLabel(i))));
  const legend = group('usage-legend');
  const perStep = budget ? '≈ ' + budget.toFixed(1) + '%' : '';
  const restore = () => {
    legend.replaceChildren();
    if (budget) legend.append(el('span', 'usage-key', 'Budget per 2 hours'), el('strong', '', perStep));
  };
  restore();
  if (budget) {
    chart.classList.add('with-budget');
    chart.style.setProperty('--level', point(100 * budget / top));
  }
  let showFocused = restore;
  steps.forEach((value, i) => {
    const times = end ? clock.format(time(i)) + ' – ' + clock.format(time(i + 1)) :
      (steps.length - i) * 2 + ' – ' + (steps.length - i - 1) * 2 + ' h ago';
    const over = budget && value > budget;
    const amount = finite(value) ? value.toFixed(1) + '% used' : 'No reading';
    const inspect = () => {
      legend.replaceChildren(el('strong', '', times), el('strong', over ? 'usage-warning' : '', amount));
      if (budget) legend.append(el('span', '', perStep + ' budget'));
    };
    const column = button('usage-step-' + i, 'usage-step', '', inspect);
    column.setAttribute('aria-label', times + ', ' + amount + (budget ? ', ' + perStep + ' budget' : ''));
    column.tabIndex = i === 0 ? 0 : -1;
    if (value > 0) {
      const bar = el('span', 'usage-column');
      bar.style.height = point(100 * value / top);
      if (over) bar.style.setProperty('--below', point(100 * budget / value));
      column.append(bar);
    }
    column.addEventListener('mouseenter', inspect);
    column.addEventListener('mouseleave', () => showFocused());
    column.addEventListener('focus', () => {
      for (const b of chart.children) b.tabIndex = b === column ? 0 : -1;
      showFocused = inspect;
      inspect();
    });
    column.addEventListener('blur', () => {
      showFocused = restore;
      restore();
    });
    column.addEventListener('keydown', event => {
      const next = { ArrowRight: i + 1, ArrowLeft: i - 1, Home: 0, End: steps.length - 1 }[event.key];
      if (next === undefined) return;
      event.preventDefault();
      chart.children[next]?.focus();
    });
    chart.append(column);
  });
  const amount = (steps.every(finite) ? '' : 'At least ') + percent.format(total) + '% of ' + period.toLowerCase() + ' quota';
  return group('usage-history usage-divider', group('usage-line', el('h2', '', 'Last 24 hours'),
    el('strong', budget && total > budget * 12 ? 'usage-warning' : '', amount)), chart, axis, legend);
}

function usageFooter(plans, usage) {
  const stale = plans.some(plan => plan.stale);
  const updated = stale ? Date.parse(snapshot.status?.now) :
    Math.max(...plans.map(plan => Date.parse(plan.provider.reading_taken_at)).filter(finite));
  const footer = group('usage-footer', usage ? activityPreview(usage) : '');
  if (finite(updated)) {
    const time = stale || new Date(updated).toDateString() !== new Date(now).toDateString() ? usageTime(updated) : clock.format(updated);
    footer.append(el('span', '', (stale ? 'Last check ' : 'Updated ') + time));
  }
  return footer;
}

function renderPace() {
  const { status, error, refresh_error, usage, modes } = snapshot;
  if (activity) {
    content.dataset.detail = 'true';
    return renderActivity(usage);
  }
  const pending = p => p.state === 'unknown' && p.reason === 'no reading yet';
  const local = (status?.providers || []).filter(p => isLocal(p.provider));
  const metered = (status?.providers || []).filter(p => !isLocal(p.provider)
    && (p.state !== 'unavailable' || p.provider === status.prioritized));
  const plans = metered.filter(p => !pending(p)).map(usagePlan);
  const routable = plans.filter(plan => !plan.provider.monitor_only);
  const choices = [...routable.map(plan => plan.provider), ...local.filter(p => p.state !== 'unavailable' || p.provider === status.prioritized)];
  const localStatus = p => p.state === 'no_quota' ? 'Ready for light, read-only work. No quota.'
    : pending(p) ? 'Checked before work starts.' : (p.reason || 'Unavailable')
      + (p.provider === status.prioritized && status.priority_state === 'unavailable' ? '. Priority paused' : '');
  const detail = plans.find(p => p.provider.provider === usageDetail?.name);
  const period = plans.length && plans.every(p => p.period === plans[0].period) ? plans[0].period : '';
  const page = group('usage-page');
  content.append(page);
  if (detail) {
    content.dataset.detail = 'true';
    page.append(detailHeader(detail), detailOutlook(detail));
  } else {
    usageDetail = null;
    if (plans.length) {
      const forecast = routable.filter(p => !p.stale || providerFact(p.provider.provider)?.rank !== 'backup');
      const together = forecast.length > 1 ? snapshot.together : null;
      addOutlook(page, forecast.length
        ? weeklyOutlook(forecast, together, metered.some(p => pending(p) && providerFact(p.provider)?.rank !== 'backup'))
        : detailOutlook(plans[0]));
    }
    if (!metered.length && local.length && !error) {
      addOutlook(page, usageHero('Local model', label(local[0].provider), localStatus(local[0])));
    } else if (!plans.length && !error) {
      const known = snapshot.config?.providers || [];
      const none = known.length && known.every(p => p.installed === false);
      const hero = usageHero('Usage', 'No readings yet', none ? 'Install a coding app to see usage.' : 'Refresh usage to check your limits.');
      hero.classList.add('usage-starting');
      addOutlook(page, hero);
      const retry = button('read-usage', 'primary', 'Refresh usage', () => refresh.click());
      retry.disabled = requesting || !!snapshot.refreshing;
      const actions = group('usage-start', retry);
      if (known.length) actions.append(button('read-providers', 'usage-link', 'Providers', () => openSetting('providers')));
      page.append(actions);
    }
    renderWelcome();
  }
  const body = group('usage-page');
  content.append(body);
  if (refresh_error) body.append(el('p', 'alert', 'Refresh failed. ' + refresh_error));
  if (error) body.append(el('p', 'alert', 'Couldn’t read usage. ' + error));
  if (detail) {
    body.append(detailUsage(detail), usageHistory(detail, plans));
    const extra = group('usage-extras usage-divider', ...furtherLimits(detail, true),
      credits(detail.provider), ...resetAdvice(detail.provider));
    if (extra.childElementCount) body.append(extra);
  } else {
    const bank = banked(plans);
    if (bank) body.append(bank);
    if (plans.length) {
      body.append(usageHeading(choices, snapshot.together, period), ...plans.map(plan => usageRow(plan, period)));
      for (const p of local) body.append(el('p', 'usage-note', label(p.provider) + ' · ' + localStatus(p)));
    }
  }
  if (!plans.length && metered.length) {
    for (const p of local) body.append(el('p', 'usage-note', label(p.provider) + ' · ' + localStatus(p)));
  }
  if (plans.length && !detail) {
    for (const p of metered.filter(pending)) body.append(el('p', 'usage-note', label(p.provider) + ' has no readings yet.'));
  }
  if (routable.length && !detail?.provider.monitor_only && modes) body.append(modePicker(modes));
  body.append(usageFooter(detail ? [detail] : plans, usage));
}

// The coding agent gives every job one of these ratings.
const ratings = ['low', 'medium', 'ultrahard'];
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

const settingsShown = () => JSON.stringify([snapshot?.config, snapshot?.swarm?.limits, snapshot?.swarm?.weekly_share, snapshot?.swarm?.capacity, at.page === 'limits' && snapshot?.swarm?.pressure, limitSummary(snapshot?.swarm), snapshot?.tools, snapshot?.modes?.auto, snapshot?.modes?.warn]);

function outdated() {
  if (view === 'pace') return snapshot !== shownPace;
  if (view === 'swarm') return JSON.stringify(snapshot?.swarm) !== shownSwarm;
  if (view === 'stats') return statsOutdated();
  return settingsShown() !== shownConfig;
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
  return names.reduce((text, name, i) => text + (sharesWork(picks[i - 1], picks[i]) ? ' or ' : joiner) + name);
}

// Two models of a list that pace decides between. A new draft has no weights yet.
function sharesWork(a, b) {
  return !!a.weight && a.weight === b.weight && !a.prioritize === !b.prioritize;
}

// What the prioritized models of a list do, or ''.
function prioritized(config, picks) {
  const preferred = picks.filter(p => p.prioritize && canWork(config, p));
  const names = preferred.map(p => findModel(config, p.model).name || p.model);
  if (!names.length) return '';
  const local = preferred.filter(p => isLocal(findModel(config, p.model).provider));
  if (local.length) {
    const locals = local.map(p => findModel(config, p.model).name || p.model);
    const goes = list(locals) + (locals.length === 1 ? ' goes' : ' go');
    if (local.length === preferred.length) return goes + ' first for small, read-only jobs.';
    // A model with a quota goes before the local one in a shared list.
    return prioritized(config, preferred.filter(p => !local.includes(p)))
      + ' ' + list(locals) + (locals.length === 1 ? ' takes' : ' take') + ' small, read-only jobs after that.';
  }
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
  return next ? label(next) + ' takes over when these models are over pace.' : 'Models with quota to spare go first.';
}

// The level that takes a job while every provider of its list is off, as the
// router picks it: the job's own or a stronger one, else the strongest below.
function standIn(config, task, rating, picks) {
  const off = p => {
    const model = findModel(config, p.model);
    return model && isOff(config, model.provider);
  };
  if (task.kind === 'image' || !picks.length || !picks.every(off)) return undefined;
  const at = tiers.indexOf(rating === 'ultrahard' ? 'frontier' : task.min_tier || 'frontier');
  return [...tiers.slice(at), ...tiers.slice(0, at).reverse()]
    .find(t => levelEntries(config, t).some(p => canWork(config, p)));
}

function listRule(config, picks, task, rating) {
  const active = picks.filter(p => canWork(config, p));
  if (!active.length) {
    const tier = standIn(config, task, rating, picks);
    return tier ? label(tier) + ' models stand in until one of these is enabled.'
      : 'No model in this list can work now. Turn on a provider or add another model.';
  }
  if (active.length === 1 && isLocal(findModel(config, active[0].model).provider)) {
    return 'Only small, read-only jobs can use this model.';
  }
  if (active.length === 1) return 'Only ' + entryName(config, active[0]) + ' does this, even when it’s used too fast.';
  const first = prioritized(config, active);
  if (first) return first + ' Then the others are tried in order.';
  const groups = [];
  active.forEach((p, i) => {
    if (i && sharesWork(active[i - 1], p)) groups.at(-1).push(p);
    else groups.push([p]);
  });
  const names = picks => list(picks.map(p => findModel(config, p.model).name || p.model));
  if (groups.length === 1) return names(active) + ' share the work by pace.';
  if (groups.length === 2 && groups[1].length > 1) {
    return names(groups[0]) + (groups[0].length > 1 ? ' go' : ' goes') + ' first. When used too fast, '
      + names(groups[1]) + ' take over and share the work by pace.';
  }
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
  content.dataset.scene = skyScene();
  const models = catalog(config);
  const total = configCount(models.length, 'model');
  const companies = new Set(models.map(m => m.provider).filter(Boolean));
  const tasks = config.kinds || [];
  const custom = tasks.filter(task => levelOf(task) === 'own').length;
  const installed = config.providers.filter(p => isHere(config, p.name));
  const found = installed.length + otherTools(installed).length;
  const { chooser, advisor } = config;
  const settings = group('cfg-section cfg-preferences', el('h3', '', 'Preferences'),
    configRow('providers', 'Providers', found ? found + ' found' : 'None installed'));
  if (chooser) {
    const current = chooser.options.find(option => isChosen(chooser, option));
    // Automatic needs a provider that is on and can run the picker.
    const canPick = chooser.options.some(o => o.provider !== 'auto' && !isOff(config, o.provider));
    const active = chooser.enabled && (chooser.found ||
      (chooser.provider === 'auto' ? canPick : !isOff(config, chooser.provider)));
    settings.append(configRow('chooser', 'Pacer AI', !active ? 'Off'
      : chooser.provider === 'auto' ? 'Automatic' : chooser.found?.label || current?.label || chooser.cli_model_id));
  }
  if (advisor) {
    const advises = advisor.enabled && catalog(config, true).some(m => !isOff(config, m.provider));
    settings.append(configRow('advisor', 'Advisor', advises ? 'On' : 'Off'));
  }
  settings.append(configRow('limits', 'Agent limits', limitSummary(snapshot.swarm)));
  settings.append(configRow('settings', 'App settings', '', 'Theme, agent activity and updates'));
  content.append(group('cfg-home',
    configHeading('Configuration', total + ' across ' + configCount(companies.size, 'provider')),
    configRow('models', 'Models', '', 'Manage models, effort options and quotas'),
    group('cfg-section cfg-levels', el('h3', '', 'Choose models by task difficulty'),
      ...tiers.map(tier => levelRow(config, tier)),
      configRow('tasks', 'Task assignments', configCount(tasks.length, 'task'),
        custom ? configCount(custom, 'custom list') + (custom === 1 ? ' overrides' : ' override') + ' these levels'
          : 'Choose models for individual tasks')),
    settings));
}

function renderAppSettings(config) {
  const theme = segmentedControl('Theme', [['plum', 'Plum', 'theme-plum'], ['blue', 'Classic Blue', 'theme-blue']],
    config.theme || 'plum', value => save([{ op: 'set_theme', theme: value }]));
  const settings = group('cfg-settings', group('card-line theme-picker', el('h3', '', 'Theme'), theme));
  if (typeof config.live_card === 'boolean') {
    settings.append(cardPicker(config, card => save([{ op: 'set_card_style', card }])));
  }
  for (const [choice, name, title] of [
    ['auto', 'Switch modes automatically', 'Switches to a lighter mode when ' +
      (severalPlans() ? 'all plans' : 'your plan') + ' may run out. Never starts Burn.'],
    ['warn', 'Tell me when the pace changes', 'Shows a card when a provider is likely to run out and when it recovers.'],
  ]) {
    const on = snapshot.modes?.[choice];
    if (typeof on !== 'boolean') continue;
    const control = toggle('modes-' + choice, name, on, () => action('set_mode_choice', { choice, on: !on }));
    const row = group('row ai-switch', el('h3', '', name), control);
    row.title = title;
    settings.append(row);
  }
  if (typeof config.monitor_grok === 'boolean') {
    settings.append(switchRow('monitor-grok', 'Monitor Grok usage', config.monitor_grok,
      { op: 'set_monitor_grok', enabled: !config.monitor_grok }));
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

function renderCustomOrder(config, task, slot, picks, empty) {
  listEditor(config, slot, 'Custom order');
  if (!picks.length) content.append(hint(empty));
  else if (!picks.some(p => canWork(config, p)) || picks.length === 1) {
    content.append(hint(listRule(config, picks, task, slot)));
  }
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
  renderCustomOrder(config, task, 'default', ownList(task) || [], creating || saved === 'own'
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
  if (own) renderCustomOrder(config, task, rating, picks, 'Nothing changes until you add a model.');
  else if (tier) taskRouting(config, tier);
  else content.append(el('p', 'cfg-note', listRule(config, base || [], task, rating)));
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
  // The current choice stays in the list, also while its provider is switched off.
  const options = chooser.options.filter(o => isHere(snapshot.config, o.provider) &&
    (isChosen(chooser, o) || !isOff(snapshot.config, o.provider)));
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

function otherTools(installed) {
  return (snapshot.tools || []).filter(t => !installed.some(p => p.name === t.name));
}

function providerTitle(name, tool) {
  const title = el('span', 'cfg-label', toolName(name));
  if (tool) title.append(el('span', 'cfg-detail', toolState(tool)));
  return title;
}

function renderProviders(config) {
  const installed = config.providers.filter(p => isHere(config, p.name));
  const others = otherTools(installed);
  if (!installed.length && !others.length) return content.append(el('p', 'empty', 'No providers installed.'));
  const metered = installed.some(p => !isLocal(p.name));
  if (metered) content.append(configHeading('Weekly reserves', 'Keep part of each plan for your own sessions.'));
  const local = [];
  for (const p of installed) {
    const name = label(p.name);
    const enabled = toggle('enable-' + p.name, name, p.enabled, () =>
      save([{ op: 'set_provider_enabled', provider: p.name, enabled: !p.enabled }]));
    if (isLocal(p.name)) {
      const tool = snapshot.tools?.find(t => t.name === p.name);
      const model = config.models.find(m => m.provider === p.name);
      const row = group('row cfg-provider', providerTitle(p.name, tool), enabled, el('div', 'cfg-detail', 'No quota'));
      const section = group('cfg-section', row);
      if (model) {
        const choice = { server: p.server, model: model.cli_model_id };
        section.append(modelAction('local-' + p.name, localModelName(p.name, choice), () => openModel(model, true)));
      }
      section.append(hint(localUse));
      local.push(section);
      continue;
    }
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
    const tool = snapshot.tools?.find(t => t.name === p.name);
    content.append(group('row cfg-provider', providerTitle(p.name, tool), enabled,
      group('cfg-reserve', field, el('span', '', '%'))));
  }
  if (metered) content.append(el('p', 'cfg-note', 'Reserve up to 90% per provider.' + (config.pace_slack > 0
    ? ' Swarmyard can go ' + config.pace_slack + '% over pace before switching providers.' : '')));
  content.append(...local);
  if (others.length) {
    const tools = group('cfg-section', el('h3', '', installed.length ? 'Also found' : 'Found on this Mac'));
    for (const tool of others) {
      tools.append(group('row cfg-provider', providerTitle(tool.name, tool)));
    }
    if (others.some(t => t.checked != null)) {
      tools.append(button('choose-providers', 'cfg-row link', 'Run setup again', () => action('onboarding_open')));
    }
    content.append(tools);
  }
}

// --- Local activity log
function renderHistory(usage) {
  subhead('Local history', 'Activity', activityBack);
  const { enabled, error } = usage;
  if (error) content.append(el('p', 'alert', error));
  const keep = usage.keep_days || 90;
  const keeps = KEEP_DAYS.some(([days]) => days === keep) ? KEEP_DAYS
    : [...KEEP_DAYS, [keep, configCount(keep, 'day')]].sort((a, b) => a[0] - b[0]);
  const menu = select('keep-days', 'Keep the log for', keeps.map(([days, text]) => [String(days), text]), String(keep),
    days => save([{ op: 'set_usage_keep_days', days: Number(days) }]));
  const settings = group('cfg-section cfg-history',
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
    home: 'Config', limits: 'Agent limits', models: 'Models', suggestions: 'Add model', assigned: 'Assigned to',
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
  else if (at.page === 'limits') renderAgentLimits();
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
  if (view === 'stats') return statsPage;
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
  const target = control?.closest('.task-field, .model-setting, .task-row, .ai-switch, .choice, .cfg-row, .row, .subhead, .stats-head') || control;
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
  const row = current?.closest('.model-setting, .cfg-row, .task-row, .removal');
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
  const controls = view === 'swarm' ? 'select, .keywords button, .keywords input, .agent-number' : 'button, select, input, textarea';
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
  return runChange(() => bridge.core.invoke('clear_usage', {}), {
    undoable: false, progress: 'Deleting…', text: 'Records deleted', focus: 'keep-records',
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
  tick();
  controls();
  showFeedback();
  if (snapshot) {
    const entry = document.activeElement?.closest('.picked')?.dataset.entry;
    content.replaceChildren();
    delete content.dataset.scene;
    delete content.dataset.detail;
    if (view === 'pace') {
      shownPace = snapshot;
      renderPace();
    } else if (view === 'swarm') {
      shownSwarm = JSON.stringify(snapshot.swarm);
      renderSwarm();
    } else if (view === 'stats') renderStats();
    else {
      shownConfig = settingsShown();
      renderConfig();
    }
    if (outputPanel && !outputPanel.isConnected) closeOutput();
    syncOutput();
    const header = $('header');
    header.hidden = content.dataset.detail === 'true';
    if (content.dataset.scene && !header.hidden) header.dataset.scene = content.dataset.scene;
    else delete header.dataset.scene;
    fitUsageHeadline();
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
        : view === 'stats' ? named(statsHeir(focus))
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
  return confirmation.open || document.activeElement?.matches('#content input, #content textarea, #content select[data-open]');
}

function accept(data) {
  const refreshed = snapshot?.refreshing && !data?.refreshing;
  snapshot = { ...data, config: editorConfig(data?.config) };
  applyTheme(snapshot.config?.theme);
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
  if (refreshed && view === 'stats') loadStats();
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

function selectTab(tab) {
  $('#' + view).setAttribute('aria-pressed', 'false');
  view = tab.id;
  tab.setAttribute('aria-pressed', 'true');
  main.setAttribute('aria-label', tab.textContent);
  render(null, 0);
  if (view === 'stats') loadStats();
}

for (const tab of document.querySelectorAll('nav button')) {
  tab.addEventListener('click', event => {
    if (view === tab.id) return;
    const direction = $('#' + view).compareDocumentPosition(tab) & Node.DOCUMENT_POSITION_FOLLOWING ? 1 : -1;
    selectTab(tab);
    if (!event.isTrusted || reduce.matches) return;
    const rows = content.querySelectorAll('.usage-plan, .cfg-row, .run-step, .run-recent, .model-row, .stats-run');
    for (const child of content.children) {
      motion(child, { opacity: .65, transform: 'translateX(' + direction * 6 + 'px)' },
        { opacity: 1, transform: 'none' }, 160);
    }
    rows.forEach((row, i) => motion(row, { opacity: .65, transform: 'translateY(4px)' },
      { opacity: 1, transform: 'none' }, 150, Math.min(i, 5) * 14));
  });
}

// The native popup hides without unloading the webview. A live-card deep
// link can still open its run after this reset. Keep unsaved forms intact.
function popupShown() {
  popupVisible = true;
  if (snapshot?.status && view === 'pace' && !activity && !fieldActive() && !pressed) render();
  else syncOutput();
}

function popupHidden() {
  popupVisible = false;
  syncOutput();
  closeOutput();
  closeOverlays();
  lastClick = null;
  pressed = false;
  choosingBurn = false;
  usageDetail = null;
  activity = null;
  resetStats();
  place = { page: 'overview' };
  if (!saving && !at.draft && !trail.some(page => page.draft)) {
    at = { page: 'home' };
    trail = [];
  }
  selectTab($('#pace'));
}

const options = $('#options');
const more = $('#more');
confirmation.addEventListener('close', () => queueMicrotask(catchUp));

function closeOverlays() {
  document.querySelector('.usage-dialog[open]')?.close();
  if (options.open) options.close();
  if (confirmation.open) confirmation.close();
}

// A confirmation is tied to the visible run, model or task. Cancel it when
// the popup loses focus or another window asks to open a different run.
addEventListener('blur', () => {
  if (!document.hasFocus()) closeOverlays();
});
dismissOnBackdrop(options);

$('#focus-offer').addEventListener('click', () => {
  options.close();
  action('focus_offer');
});
more.addEventListener('click', () => {
  $('#focus-offer').hidden = !snapshot?.has_offer;
  for (const id of ['providers', 'chooser']) {
    $('#' + id + '-page').hidden = !snapshot?.config?.[id] || !!snapshot.config.error;
  }
  more.setAttribute('aria-expanded', 'true');
  options.showModal();
});
options.addEventListener('close', () => more.setAttribute('aria-expanded', 'false'));
function openSetting(page) {
  options.close();
  $('#config').click();
  openPage({ page });
}
for (const page of ['providers', 'chooser', 'limits']) {
  const item = $('#' + page + '-page');
  item.append(icon('next'));
  item.addEventListener('click', () => openSetting(page));
}
$('#setup-again').addEventListener('click', () => {
  options.close();
  action('onboarding_open');
});

// A click on the live card leads to its swarm.
function showSwarm(id) {
  closeOverlays();
  if (view !== 'swarm') $('#swarm').click();
  if (id == null) return openConnectedApps();
  if (snapshot?.swarm?.swarms?.some(s => s.id === id)) openSwarm(id);
  else showSwarms();
}

function showSwarms() {
  closeOverlays();
  place = { page: 'overview' };
  if (view !== 'swarm') $('#swarm').click();
  else render();
}

// A full reset date or a longer status must share one line with live output.
// Measure the actual typeface once per render, independently of the token count.
function fitUsageHeadline() {
  const box = $('.usage-hero.interactive .usage-headline');
  if (!box) return;
  const title = box.querySelector('strong');
  title.style.removeProperty('font-size');
  const room = box.clientWidth - 8;
  const width = title.offsetWidth;
  if (room > 0 && width > room) {
    const size = parseFloat(getComputedStyle(title).fontSize);
    title.style.fontSize = Math.floor(size * room / width) + 'px';
  }
}
window.addEventListener('resize', fitUsageHeadline);

// Measure unconstrained content even when the host clips the window to the screen.
function resize() {
  if (!bridge) return;
  const list = content.querySelector('.activity-page');
  const reader = view === 'swarm' && place.page === 'report';
  const wide = reader && !!place.wide;
  document.body.classList.toggle('wide-report', wide);
  const desired = list ? parseInt(getComputedStyle(list).getPropertyValue('--activity-height'), 10)
    : content.getBoundingClientRect().height;
  const height = Math.ceil($('#panel').getBoundingClientRect().height -
    main.getBoundingClientRect().height + (reader ? 650 :
      view === 'stats' || (view === 'swarm' && place.page === 'overview') ? Math.min(desired, 620) : desired));
  Promise.resolve(bridge.core.invoke('resize', { height, wide })).catch(() => {});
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
  if ($('#read-usage')) $('#read-usage').disabled = busy;
  refresh.setAttribute('aria-disabled', String(busy));
  refresh.setAttribute('aria-busy', String(busy));
  refresh.title = busy ? 'Refreshing…' : 'Refresh usage';
  refresh.setAttribute('aria-label', refresh.title);
  login.disabled = changingLogin || typeof snapshot?.autostart !== 'boolean';
  login.setAttribute('aria-checked', String(!!snapshot?.autostart));
  const unread = !!snapshot?.swarm?.swarms?.some(s => s && isNew(s));
  $('#swarm').classList.toggle('unread', unread);
  $('#swarm').setAttribute('aria-label', unread ? 'Swarm, new result' : 'Swarm');
  bankNotice();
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
    say('Up to date · ' + snapshot.version);
    setTimeout(() => { if (!updating) say('Check for updates'); }, 6000);
  } catch (error) {
    say('Check for updates');
    options.close();
    report(error);
  }
  update.removeAttribute('aria-busy');
  updating = false;
});
$('#quit').addEventListener('click', () => action('quit'));
document.addEventListener('keydown', event => {
  if (view === 'pace' && activity && (event.metaKey || event.ctrlKey) && event.key === 'f'
      && !confirmation.open && !options.open) {
    event.preventDefault();
    activitySearch();
    return;
  }
  // Holding Enter must not also press what takes the place of a button.
  if (event.key === 'Enter' && event.repeat) event.preventDefault();
  if (event.key === 'Escape' && !event.isComposing) {
    event.preventDefault();
    if (options.open || confirmation.open) return closeOverlays();
    if (editPage() && saving) return;
    if (view === 'pace' && activity) {
      activityBack();
      return;
    }
    if (view === 'stats' ? closeStatsRun() : view === 'swarm' ? swarmEscape() : view === 'pace' && closeRow()) return;
    if (outputPanel) return $('.output-toggle').click();
    if (view !== 'config') action('hide');
    else if (at.page === 'task' && at.draft) cancelDescription();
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
    await bridge.event.listen('popup-hidden', popupHidden);
    await bridge.event.listen('popup-shown', popupShown);
    document.addEventListener('visibilitychange', syncOutput);
    await bridge.event.listen('open-swarm', event =>
      event.payload == null ? showSwarms() : showSwarm(event.payload));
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
    if (document.hidden || !snapshot?.status) return;
    if (view === 'pace' && !activity && !pressed && !fieldActive()) render();
    else if (view === 'stats') loadStats();
    else {
      tick();
      bankNotice();
    }
  }, 60000);
  setInterval(() => {
    if (document.hidden || view !== 'swarm' || !snapshot) return;
    tick();
    updateTimes();
  }, 5000);
}

start();
