'use strict';

function limitSummary(data) {
  if (!data?.limits) return '';
  if (data.error || !data.swarms) return 'Unavailable';
  const { working, queued } = swarmLoad(data.swarms);
  const max = data.capacity ?? data.limits.at_once;
  const slots = slotSummary(working, max);
  return slots + (queued ? ' · ' + queued + ' queued' : '');
}

function agentLimitsLink(data) {
  const link = swarmLink('limits', 'Agent limits', limitSummary(data), () => visitSwarm({ page: 'limits' }));
  link.classList.add('limits-link');
  return link;
}

function renderAgentLimits() {
  if (view === 'swarm') content.append(swarmHeader('Agent limits'));
  const data = snapshot.swarm;
  if (!data?.limits || !finite(data.weekly_share)) {
    content.append(el('p', 'alert', snapshot.config?.error || 'Couldn’t load agent limits.'));
    return;
  }
  const limits = { ...data.limits, weekly_share: data.weekly_share };
  const cap = data.capacity ?? limits.at_once;
  const hints = {
    at_once: cap === limits.at_once ? 'Maximum working at the same time' : 'Current mode uses ' + cap + ' slots',
    agents: 'Total agents, including later rounds',
    hours: 'Time while this Mac is awake',
    weekly_share: 'Maximum share of each weekly quota',
  };
  function field(row) {
    const current = limits[row.key];
    const commit = value => {
      const op = row.key === 'weekly_share' ? 'set_swarm_weekly_share' : 'set_swarm_limits';
      save([{ op, [row.key]: Number(value) }], { text: row.name + ' set to ' + row.text(Number(value)) });
    };
    const menu = row.numeric
      ? agentNumber(row, current, commit, message => feedback(message, true))
      : select('limit-' + row.key, row.name, limitChoices(row, current), current, commit);
    return group('row agent-field', group('agent-label', el('h3', '', row.name),
      el('p', '', hints[row.key])), menu);
  }
  const { working: n, queued } = swarmLoad(data.swarms);
  const slots = slotMeter(n, cap);
  const status = data.error || !data.swarms ? 'Live counts unavailable.'
    : queued ? limitSummary(data) + '. ' + queueNote(n, cap)
    : n >= cap ? n + ' working. New steps wait for a free slot.'
    : n + ' working now. ' + (cap - n) + (cap - n === 1 ? ' slot free.' : ' slots free.');
  const history = [];
  const h = data.pressure;
  if (h?.active && !data.error) {
    const count = n => n.toLocaleString('en');
    const line = group('pressure-heading', el('strong', '', 'At this limit'),
      el('span', '', 'Peak queue ' + count(h.peak_queue)));
    line.title = 'Up to 7 days since the last change in capacity';
    const note = el('p', '', 'Queued at full capacity for ' + count(h.full_queue) + ' of ' +
      count(h.active) + (h.active === 1 ? ' active minute.' : ' active minutes.'));
    const section = group('pressure-history', line, note);
    if (h.suggested && !(queued && n < cap)) {
      const reason = h.suggested > cap ? 'Your plans have room for more work.' : 'A plan is close to its limit or may run out early.';
      const advice = el('p', 'capacity-advice');
      advice.append(el('strong', '', 'Try ' + h.suggested + (h.suggested === 1 ? ' slot. ' : ' slots. ')), reason);
      section.append(advice);
    }
    history.push(section);
  }
  content.append(group('agent-limits',
    el('h2', '', 'Across all swarms'), field(limitRows[0]), ...(data.error || !data.swarms ? [] : [slots]), el('p', '', status), ...history,
    el('h2', '', 'Per swarm'), ...limitRows.slice(1).map(field),
    el('p', 'limits-note', 'These limits apply to new swarms.')));
}

async function openRunReport(swarm) {
  visitSwarm({ page: 'report', swarm });
  const reader = place;
  try {
    reader.text = await bridge.core.invoke('read_result', { id: swarm.id });
    if (!reader.text) reader.error = 'No result is available yet.';
  } catch (error) {
    reader.error = String(error);
  }
  if (place === reader && view === 'swarm') render('title', 0);
}

// A report is untrusted text. Render structure only, with no navigation,
// requests for embedded images, or raw HTML from an agent.
function formattedReport(text) {
  const md = window.markdownit({ html: false, linkify: false });
  md.renderer.rules.image = (tokens, i) => md.utils.escapeHtml(tokens[i].content);
  md.renderer.rules.link_open = () => '<span class="report-link">';
  md.renderer.rules.link_close = () => '</span>';
  const article = el('article', 'report-text');
  article.innerHTML = md.render(text);
  return article;
}

async function copyReport(text) {
  try {
    await navigator.clipboard.writeText(text);
  } catch {
    const box = el('textarea', 'run-clipboard');
    const focus = document.activeElement;
    box.value = text;
    box.readOnly = true;
    document.body.append(box);
    box.select();
    let copied = false;
    try {
      copied = document.execCommand('copy');
    } catch {
      // The report itself stays selectable.
    } finally {
      box.remove();
      focus?.focus({ preventScroll: true });
    }
    if (!copied) return feedback('Select the text and press ⌘C to copy.', true, 'swarm');
  }
  feedback('Markdown copied', false, 'swarm', false);
}

function renderRunReport() {
  const { swarm, text, error } = place;
  const header = swarmHeader('Result');
  header.classList.add('report-header');
  header.append(button('width', 'link', place.wide ? 'Narrow' : 'Expand', () => {
    place.wide = !place.wide;
    render();
  }));
  const editor = commandButton('editor', 'link', 'Open in editor', busy.get(swarm.id),
    () => send(swarm.id, 'Opening…', 'open_result', { id: swarm.id }));
  content.append(header);
  if (!text) {
    content.append(el('p', 'report-status', error || 'Loading result…'));
    if (error) content.append(editor);
    return;
  }
  const toggle = button('source', 'link', place.raw ? 'Formatted' : 'Markdown', () => {
    place.raw = !place.raw;
    render('source', 0);
  });
  const tools = group('report-actions', toggle, button('copy-report', 'link', 'Copy', () => copyReport(text)));
  if (!place.article) {
    try { place.article = formattedReport(text); }
    catch { place.raw = true; toggle.hidden = true; }
  }
  const body = place.raw ? el('pre', 'report-text report-raw', text) : place.article;
  const sections = [...body.querySelectorAll('h2,h3')];
  if (sections.length > 1) {
    const menu = select('sections', 'Jump to section', [['', 'Sections'], ...sections.map((s, i) =>
      [i, s.textContent.slice(0, 60)])], '', value => {
        if (value !== '') sections[Number(value)].scrollIntoView({ block: 'start' });
        menu.value = '';
      });
    tools.prepend(menu);
  }
  header.after(tools);
  const detail = button('report-run', 'link', 'Run ' + swarm.id, () => {
    if (place.parent.page === 'run') leaveSwarm();
    else openSwarm(swarm.id);
  });
  content.append(group('report-origin', folder(swarm.project), detail), body,
    group('report-footer', editor, button('all-runs', 'link', 'All swarms', () => {
      while (place.parent) place = place.parent;
      render(place.focus, place.top);
    })));
}
