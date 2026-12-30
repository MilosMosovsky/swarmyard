#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright", "Pillow"]
# ///
"""Exercise the Stats tab with the example report and made-up edge cases.

Run scripts/check-stats.py [folder] to also keep a picture of each state.
"""
from concurrent.futures import ProcessPoolExecutor
from copy import deepcopy
from datetime import UTC, datetime, timedelta
import json
import re
import runpy
import sys
from pathlib import Path
from zoneinfo import ZoneInfo

from playwright.sync_api import expect, sync_playwright

pictures = runpy.run_path(str(Path(__file__).with_name("readme-pictures.py")))
SHOTS = Path(sys.argv[1]) if len(sys.argv) > 1 else None
EXAMPLE = json.loads((pictures["ROOT"] / "tests/fixtures/stats/report.json").read_text())
NOW = datetime.fromisoformat(EXAMPLE["now"])
HOME = "Europe/Bratislava"
# Answers like the app: the provider and the pages, of 50 each, limit only the runs.
APP = """{
  const data = %s;
  const calls = window.calls = [];
  const pageOf = (runs, provider, pages) => {
    const mine = runs.filter(r => !provider || r.provider === provider);
    return {runs: mine.slice(0, 50 * pages), more: mine.length > 50 * pages};
  };
  const answers = {
    snapshot: () => data.snapshot,
    stats_report: ({period, provider, pages}) => {
      const report = structuredClone(data.reports[period] || data.reports.day);
      if (report.work) report.work.page = pageOf(report.work.page.runs, provider, pages);
      if (report.work && window.picked) report.work.comparison.with = report.work.comparison.choices.find(c => c.id === picked);
      return report;
    },
    stats_compare_with: ({model}) => { window.picked = model; return null; },
  };
  window.data = data;
  window.__TAURI__ = {
    core: {invoke: async (name, args) => {
      calls.push([name, args]);
      if (window.wait) await window.wait;
      if (window.failing === name) throw 'The database is locked';
      return answers[name]?.(args) ?? null;
    }},
    event: {listen: async (name, callback) => {
      window.addEventListener(name, event => callback({payload: event.detail}));
    }},
  };
}"""


def ago(**time):
    return (NOW - timedelta(**time)).isoformat()


def days(count, now=NOW, zone=HOME):
    """The buckets of a view by day."""
    today = now.astimezone(ZoneInfo(zone)).replace(hour=0, minute=0, second=0, microsecond=0)
    # In local time, so the days when the clocks change are shorter or longer.
    return [(today - timedelta(days=back)).astimezone(UTC).isoformat() for back in reversed(range(count))]


def by_day(report, period, count):
    report.update(period=period, buckets=days(count))
    report["agents"] = [dict(running=(3 * i) % 7, waiting=max(0, (5 * i) % 9 - 4), slots=6) for i in range(count)]
    report["agents"][2] = None
    for limit in report["limits"]:
        for n, line in enumerate(limit["lines"]):
            line["points"] = [dict(at=(datetime.fromisoformat(start) + timedelta(hours=13)).isoformat(),
                                   used=(14 * ((i + 2 * n) % 7) + 6 + n * 5), pace=min(100, 14.3 * ((i + 2 * n) % 7) + 9),
                                   joined=i not in (0, 4), reset=i > 0 and (i + 2 * n) % 7 == 0)
                              for i, start in enumerate(report["buckets"])]
    if report["work"]:
        report["work"]["started"] = [dict(runs=0, tokens=0)] * count
    return report


def example():
    return deepcopy(EXAMPLE)


def old_account():
    """The only reading of one account is from before the period."""
    report = example()
    report["limits"][0]["lines"][1]["points"] = []
    report["limits"][1]["lines"][0]["points"] = []
    return report


def nothing():
    report = example()
    report.update(agents=[None] * 24, work=None)
    for limit in report["limits"]:
        limit.update(lines=[], five_hour_peak=None)
    return report


def quiet():
    """Runs exist, but none in this period, and older ones were deleted."""
    report = nothing()
    report["work"] = example()["work"]
    report["work"].update(providers=[], page=dict(runs=[], more=False))
    report["work"]["comparison"].update(estimate=None, left_out=dict(runs=0, tokens=0, unknown_models=[]))
    return report


def off():
    report = by_day(example(), "month", 30)
    report.update(recording=False, kept_from=ago(days=7))
    report["agents"][:23] = [None] * 23
    return report


def partial():
    """Only runs that nobody could count or compare."""
    report = example()
    work = report["work"]
    work["providers"] = [
        dict(provider="claude", runs=3, open=1, partial=2, uncounted=0, models=[work["providers"][0]["models"][0]]),
        dict(provider="codex", runs=2, open=0, partial=0, uncounted=2, models=[]),
    ]
    work["comparison"].update(estimate=None, left_out=dict(runs=5, tokens=1060592, unknown_models=[]))
    work["page"]["runs"] = [r for r in work["page"]["runs"] if r["counted"] != "complete"]
    return report


def single():
    report = example()
    report["agents"] = [None] * 24
    report["agents"][9] = dict(running=2, waiting=1, slots=6)
    for limit in report["limits"]:
        limit["lines"] = [dict(line, points=[line["points"][9]]) for line in limit["lines"][:1]]
    report["limits"] = report["limits"][:2]
    work = report["work"]
    work["providers"] = [dict(work["providers"][1], runs=1, open=0, uncounted=0, models=work["providers"][1]["models"][:1])]
    work["page"]["runs"] = [work["page"]["runs"][3]]
    work["comparison"].update(estimate=dict(saved=122500, extra=0, net=122500, runs=1, maybe_higher=0),
                              left_out=dict(runs=0, tokens=0, unknown_models=[]))
    return report


def long_names():
    report = example()
    work = report["work"]
    name = "bartowski/Qwen-4-Coder-Next-480B-A35B-Instruct-GGUF-Q4_K_M"
    work["providers"][0]["models"][0].update(model=name, input=1234567890, cache_read=98765432100, output=345678901)
    work["providers"][2]["models"][1]["model"] = "gemini-helium-experimental-long-context-2026-12-24"
    work["comparison"]["with"] = dict(id="opus", name="Opus 5.6 Long Context Preview Extended")
    work["comparison"]["choices"][2] = work["comparison"]["with"]
    work["comparison"]["estimate"].update(saved=1234567890, extra=98765432100, net=-97530864210)
    report["limits"][0]["lines"][0]["account"] = "somebody.with.a.long.name@company.example.com"
    report["limits"][0]["five_hour_peak"]["account"] = "somebody.with.a.long.name@company.example.com"
    for run in work["page"]["runs"]:
        run.update(model=name, step=f"{run['step']} and everything else in the authentication module",
                   job="Audit the login, the password reset and the session handling of the shop")
    return report


def even():
    report = single()
    report["work"]["comparison"]["estimate"].update(saved=0, net=0)
    return report


def many():
    """300 runs in a day, and one of them where nobody expects it."""
    report = example()
    work = report["work"]
    first = work["page"]["runs"][3]
    runs = []
    for i in range(300):
        unexpected = i == 137
        provider, model = ("antigravity", "Gemini Helium") if unexpected else \
            [("claude", "Opus 5.6"), ("codex", "GPT-6.2 Sol")][i % 2]
        why = dict(scope="any", cause="next_choice", passed_over=[
            dict(provider="claude", reason=dict({"is": "five_hour_window"}, limit=70, until=ago(hours=6))),
            dict(provider="codex", reason=dict({"is": "at_limit"}, until=ago(hours=-60)))]) if unexpected \
            else dict(scope="any", cause=["most_unused", "rotation", "first_choice"][i % 3], pace=dict(speed=1.4, ahead=-6.5))
        # Several start in the same minute.
        start = 5 + i // 3 * 14
        runs.append(dict(first, id=1000 - i, provider=provider, model=model, why=why, step=f"Check file {300 - i}",
                         started_at=ago(minutes=start), ended_at=ago(minutes=start - 4)))
    work["page"]["runs"] = runs
    counts = first["tokens"]
    work["providers"] = [dict(provider=p, runs=n, open=0, partial=0, uncounted=0,
                              models=[dict(model=m, **{k: v * n for k, v in counts.items()})])
                         for p, n, m in [("claude", 150, "Opus 5.6"), ("codex", 149, "GPT-6.2 Sol"),
                                         ("antigravity", 1, "Gemini Helium")]]
    work["comparison"].update(estimate=dict(saved=20300000, extra=1240000, net=19060000, runs=300, maybe_higher=149),
                              left_out=dict(runs=0, tokens=0, unknown_models=[]))
    return report


def reasons():
    """One run for each word that src/pace/why.rs knows, and one that it does not."""
    source = (pictures["ROOT"] / "src/pace/why.rs").read_text()

    def words(name):
        body = source.split(f"pub enum {name} {{")[1].split("\n}")[0]
        found = re.findall(r"^    ([A-Z]\w*)", body, re.M)
        return [re.sub(r"(?<!^)(?=[A-Z])", "_", word).lower() for word in found] + ["of_a_later_version"]

    facts = dict(limit=70, points=12.4, share=10, speed=.8)
    timed = dict(facts, until=ago(hours=-5))
    whys = [dict(scope=word, cause="most_unused") for word in words("Scope")]
    whys += [dict(scope="any", cause=word, pace=dict(speed=.9, ahead=4)) for word in words("Cause")]
    whys += [dict(scope="any", cause="next_choice", passed_over=[dict(provider="claude", reason=dict({"is": word}, **(
                  timed if word in ("at_limit", "only_reserve_left", "five_hour_window") else facts)))])
             for word in words("Reason")]
    report = example()
    run = report["work"]["page"]["runs"][3]
    report["work"]["page"]["runs"] = [dict(run, id=i + 1, why=why) for i, why in enumerate(whys)]
    return report


def not_started():
    """The only run failed before its start."""
    report = single()
    work = report["work"]
    work["providers"] = [dict(provider="codex", runs=1, open=0, partial=0, uncounted=0, models=[])]
    work["page"]["runs"] = [dict(work["page"]["runs"][0], provider="codex", started_at=None, outcome="failed",
                                 counted="unknown", tokens=None)]
    work["comparison"].update(estimate=None, left_out=dict(runs=1, tokens=0, unknown_models=[]))
    return report


def other_peak():
    """One account has the only line, and another one the highest 5-hour use."""
    report = single()
    report["limits"][0]["five_hour_peak"]["account"] = "work"
    return report


def only_five_hours():
    """The weekly quota of Claude could not be read, only the 5-hour one."""
    report = example()
    report["limits"][0]["lines"] = []
    return report


def late_today(zone, now):
    """A week whose last reading is from 15 minutes ago, shortly before midnight."""
    report = example()
    now = datetime.fromisoformat(now).replace(tzinfo=ZoneInfo(zone)).astimezone(UTC)
    report.update(period="week", now=now.isoformat(), buckets=days(7, now, zone), agents=[None] * 7, work=None)
    point = dict(at=(now - timedelta(minutes=15)).isoformat(), used=42, pace=60, joined=False, reset=False)
    report["limits"] = [dict(report["limits"][1], lines=[dict(account="", points=[point])])]
    return report


def new_reasons():
    report = example()
    runs = report["work"]["page"]["runs"] = report["work"]["page"]["runs"][3:6]
    whys = [dict(cause="only_option", passed_over=[dict(provider="claude", reason={"is": "used_last_time"})]),
            dict(cause="priority", passed_over=[dict(provider="codex", reason={"is": "not_prioritized"})]),
            dict(cause="all_ahead_of_pace", pace=dict(speed=.8, ahead=15),
                 passed_over=[dict(provider="claude", reason={"is": "ahead_of_pace", "points": 10})])]
    for run, provider, why in zip(runs, ("codex", "claude", "codex"), whys):
        run.update(provider=provider, why=dict(why, scope="any"))
    return report


def open_stats(context, report, reports=None, theme="plum"):
    snapshot = pictures["popup"](dict(pictures["settings"](), theme=theme))
    snapshot["status"]["now"] = report["now"]
    page = context.new_page()
    page.set_default_timeout(18000)
    page.on("pageerror", lambda error: problems.append(str(error)))
    page.add_init_script(pictures["desktop_data"]()[1])
    page.add_init_script(APP % json.dumps(dict(snapshot=snapshot, reports={"day": report, **(reports or {})})))
    page.goto((pictures["SITE"] / "index.html").as_uri())
    page.locator("#stats").click()
    expect(page.locator(".stats-page")).to_be_visible()
    return page


problems = []


def tidy(page):
    """Nothing runs out of its box, and no two numbers touch."""
    found = page.evaluate("""() => {
        const out = [];
        const main = document.querySelector('main');
        if (main.scrollWidth > main.clientWidth) out.push('scrolls sideways');
        const lines = [...document.querySelectorAll('.stats-tokens tr, .stats-values, .stats-keys, .stats-sides, .stats-head, .stats-run, .stats-row, .stats-net')];
        for (const line of lines) {
            const boxes = [];
            const walk = document.createTreeWalker(line, NodeFilter.SHOW_TEXT);
            while (walk.nextNode()) {
                const node = walk.currentNode;
                if (!node.data.trim() || node.parentElement.closest('select, option')) continue;
                const range = document.createRange();
                range.selectNodeContents(node);
                const text = range.getBoundingClientRect();
                const box = node.parentElement.getBoundingClientRect();
                const clipped = getComputedStyle(node.parentElement).overflow !== 'visible';
                const right = clipped ? Math.min(text.right, box.right) : text.right;
                boxes.push({text: node.data, left: text.left, right, top: text.top, bottom: text.bottom});
            }
            for (const a of boxes) for (const b of boxes) {
                if (a === b || a.left > b.left || a.top >= b.bottom - 2 || b.top >= a.bottom - 2) continue;
                if (b.left - a.right < 3.5) out.push(a.text + ' | ' + b.text);
            }
        }
        const words = document.body.innerText;
        if (/[$€£]|\\bcosts?\\b|\\bprices?\\b|undefined|NaN|\\[object/i.test(words)) out.push('a word that must not be here');
        return out;
    }""")
    assert not found, found


def shoot(page, name, theme, hover=None):
    tidy(page)
    if not SHOTS:
        return
    page.evaluate("document.activeElement?.blur()")
    page.locator(hover).first.hover() if hover else page.mouse.move(900, 0)
    SHOTS.mkdir(parents=True, exist_ok=True)
    page.locator("#panel").screenshot(path=SHOTS / f"{name}-{theme}.png", omit_background=True)


def check_pictures(context, theme):
    context_name = f"{theme[0]}-{theme[1]}"
    for name, report in [("example", example()), ("nothing", nothing()), ("quiet", quiet()), ("off", off()),
                         ("partial", partial()), ("single", single()), ("long", long_names()), ("many", many()),
                         ("even", even()), ("week", by_day(example(), "week", 7))]:
        page = open_stats(context, report, {report["period"]: report}, theme=theme[0])
        page.locator(f'[data-key="stats-{report["period"]}"]').click()
        page.wait_for_function("!statsPage.loading")
        shoot(page, name, context_name)
        if name == "example":
            page.locator('[data-key="stats-run-3"]').click()
            shoot(page, "opened", context_name, hover='[data-key="stats-run-4"]')
            page.keyboard.press("Escape")
            page.locator('[data-key="stats-about"]').click()
            shoot(page, "about", context_name)
        page.close()
    page = open_stats(context, example(), theme=theme[0])
    page.set_viewport_size({"width": 408, "height": 670})
    shoot(page, "window", context_name, hover='[data-key="stats-agents"]')
    shoot(page, "hover-estimate", context_name, hover='[data-key="stats-about"]')
    page.close()
    page = open_stats(context, many(), theme=theme[0])
    page.set_viewport_size({"width": 408, "height": 670})
    page.locator('[data-key="stats-earlier"]').scroll_into_view_if_needed()
    shoot(page, "hover-earlier", context_name, hover='[data-key="stats-earlier"]')
    page.close()


def check_failures(context, theme):
    page = open_stats(context, many(), theme=theme[0])
    page.set_viewport_size({"width": 408, "height": 670})
    name = f"{theme[0]}-{theme[1]}"
    page.evaluate("window.failing = 'stats_compare_with'")
    page.locator('[data-key="stats-model"]').select_option("sol")
    expect(page.locator(".stats-head + .edit-error")).to_be_visible()
    shoot(page, "failed-model", name)
    page.evaluate("window.failing = 'stats_report'")
    page.locator('[data-key="stats-earlier"]').press("Enter")
    expect(page.locator(".edit-error")).to_be_visible()
    page.locator(".edit-error").scroll_into_view_if_needed()
    shoot(page, "failed-earlier", name)
    page.evaluate("window.failing = 'stats_report'")
    page.locator('[data-key="stats-week"]').click()
    expect(page.locator('[data-key="stats-retry"]')).to_be_visible()
    shoot(page, "failed", name)
    page.close()


def check_states(context):
    page = open_stats(context, old_account())
    limits = page.locator(".stats-provider")
    expect(limits.nth(0).locator(".stats-plot .stats-account-1")).to_have_count(0)
    expect(limits.nth(1)).to_contain_text("No readings")
    page.close()

    page = open_stats(context, nothing())
    body = page.locator(".stats-page")
    expect(body).to_contain_text("No runs recorded yet")
    expect(body).to_contain_text("No samples in this period")
    expect(body.get_by_text("No readings")).to_have_count(3)
    expect(body.locator(".stats-tokens, .stats-run, .stats-net")).to_have_count(0)
    page.close()

    page = open_stats(context, quiet())
    expect(page.locator(".stats-page")).to_contain_text("No runs in this period")
    page.close()

    page = open_stats(context, off())
    expect(page.locator(".stats-page")).to_contain_text("Recording is off")
    expect(page.locator(".stats-page")).to_contain_text("kept from Tue 22 Dec. Limits have their own history.")
    page.locator('[data-key="stats-history"]').click()
    expect(page.locator("#pace")).to_have_attribute("aria-pressed", "true")
    page.close()

    page = open_stats(context, partial())
    tokens = page.locator(".stats-tokens")
    expect(page.locator(".stats-page")).to_contain_text("No run can be compared yet")
    expect(page.locator(".stats-total")).to_have_text("At least 1.06M")
    expect(tokens).to_contain_text("1 still running, 2 partly counted")
    expect(tokens.locator("tbody").nth(1)).to_contain_text("2 not counted")
    expect(tokens.locator("tbody").nth(1)).not_to_contain_text(re.compile(r"\b0\b"))
    page.close()

    # A first answer that fails, then one that works, then a failed refresh.
    page = open_stats(context, example())
    page.evaluate("window.failing = 'stats_report'")
    page.locator('[data-key="stats-week"]').click()
    alert = page.locator("#content .alert")
    expect(alert).to_contain_text("The database is locked")
    expect(page.locator(".stats-page")).to_have_count(0)
    page.evaluate("window.failing = null")
    page.locator('[data-key="stats-retry"]').click()
    expect(alert).to_have_count(0)
    expect(page.locator(".stats-run")).to_have_count(11)
    page.evaluate("window.failing = 'stats_report'; loadStats()")
    expect(alert).to_be_visible()
    expect(page.locator(".stats-run")).to_have_count(11)
    page.close()


def check_graphs(context):
    page = open_stats(context, example())
    agents = page.locator('[data-key="stats-agents"]')
    # The example has no sample in its first hour and one before the gap.
    lines = agents.locator("path.stats-line").get_attribute("d")
    samples = [bool(a) for a in EXAMPLE["agents"]]
    groups = sum(1 for i, seen in enumerate(samples) if seen and not (i and samples[i - 1]))
    assert lines.count("M") == groups and groups > 1, lines
    agents.focus()
    expect(agents).to_have_attribute("aria-valuenow", "24")
    agents.press("Home")
    expect(agents).to_have_attribute("aria-valuetext", "16:00 – 17:00: no sample")
    agents.press("ArrowRight")
    expect(agents).to_have_attribute("aria-valuetext", "17:00 – 18:00: 1 running, 1 waiting, 6 slots")
    page.evaluate("loadStats()")
    page.wait_for_function("!statsPage.loading")
    expect(agents).to_be_focused()
    expect(agents).to_have_attribute("aria-valuenow", "2")
    claude = page.locator('[data-key="stats-limit-claude"]')
    expected = sum(not p["joined"] for p in EXAMPLE["limits"][0]["lines"][0]["points"])
    assert claude.locator("path.stats-line.stats-account-0").get_attribute("d").count("M") == expected
    page.close()

    page = open_stats(context, single())
    agents = page.locator('[data-key="stats-agents"]')
    assert agents.locator("path.stats-line").evaluate("p => p.getBoundingClientRect().width") > 8
    dot = page.locator('[data-key="stats-limit-claude"] .stats-dot')
    expect(dot).to_have_count(1)
    assert dot.evaluate("d => d.getBoundingClientRect().width") >= 7
    page.close()

    page = open_stats(context, by_day(example(), "week", 7))
    expect(page.locator('[data-key="stats-limit-codex"] .stats-reset')).to_have_count(0)
    expect(page.locator('[data-key="stats-limit-claude"] .stats-reset')).to_have_count(1)
    page.close()


def check_keyboard(context, _):
    page = open_stats(context, example(), {"week": by_day(example(), "week", 7)})
    week = page.locator('[data-key="stats-week"]')
    week.focus()
    week.press("Enter")
    expect(week).to_have_attribute("aria-pressed", "true")
    expect(week).to_be_focused()
    page.wait_for_function("statsPage.report?.period === 'week'")
    expect(week).to_be_focused()

    model = page.get_by_role("combobox", name="Compared with")
    model.focus()
    model.select_option("sol")
    expect(page.locator(".stats-net")).to_contain_text("GPT-6.2 Sol input tokens")
    expect(model).to_be_focused()
    assert ["stats_compare_with", {"model": "sol"}] in page.evaluate("calls")
    page.evaluate("window.failing = 'stats_compare_with'")
    model.select_option("opus")
    expect(page.locator(".edit-error")).to_contain_text("The database is locked")
    expect(model).to_have_value("sol")

    run = page.locator('[data-key="stats-run-3"]')
    run.focus()
    run.press("Enter")
    expect(run).to_have_attribute("aria-expanded", "true")
    details = page.locator(".stats-details")
    expect(run).to_contain_text("Checks Claude’s findings")
    expect(details).not_to_contain_text("Checks Claude’s findings")
    expect(details).to_contain_text("No other model could take it.")
    expect(details).to_contain_text("Codex was at its limit until Fri 1 Jan 09:00")
    expect(details).to_contain_text("Done in 20m")
    expect(details).to_contain_text("64K input, 410K cached, 9.1K output")
    page.evaluate("loadStats()")
    page.wait_for_function("!statsPage.loading")
    expect(run).to_be_focused()
    expect(details).to_be_visible()
    # Periodic snapshots leave the page alone.
    row = run.element_handle()
    page.evaluate("s => accept(structuredClone(s))", page.evaluate("data.snapshot"))
    assert row.evaluate("r => r.isConnected")
    page.keyboard.press("Escape")
    expect(details).to_have_count(0)
    expect(run).to_be_focused()
    assert ["hide", None] not in page.evaluate("calls")
    page.keyboard.press("Escape")
    page.wait_for_function("calls.some(c => c[0] === 'hide')")

    run.press("Enter")
    page.evaluate("popupHidden()")
    expect(page.locator("#pace")).to_have_attribute("aria-pressed", "true")
    page.locator("#stats").click()
    expect(details).to_have_count(0)
    # The answer to an earlier question must not replace a newer one.
    page.evaluate("""() => {
        window.wait = new Promise(resolve => { window.go = resolve; });
        document.querySelector('[data-key="stats-week"]').click();
        window.wait = null;
        document.querySelector('[data-key="stats-day"]').click();
    }""")
    page.wait_for_function("!statsPage.loading")
    page.evaluate("go()")
    page.wait_for_timeout(50)
    assert page.evaluate("statsPage.report.period") == "day"
    page.close()


def check_header(context, theme):
    report = example()
    for width in (408, 380, 360):
        page = open_stats(context, report)
        page.set_viewport_size({"width": width, "height": 700})
        page.evaluate("""() => {
            const swarm = document.querySelector('#swarm');
            swarm.classList.add('unread');
            document.querySelector('#pace').dataset.banked = 12;
        }""")
        assert page.evaluate("""() => {
            const boxes = [...document.querySelectorAll('nav button, #refresh, #more')].map(b => b.getBoundingClientRect());
            const header = document.querySelector('header').getBoundingClientRect();
            return boxes.every((b, i) => Math.abs(b.top + b.height / 2 - boxes[0].top - boxes[0].height / 2) < 1
                && (!i || b.left >= boxes[i - 1].right)) && boxes.at(-1).right <= header.right - 8
                && [...document.querySelectorAll('nav button')].every(b => {
                    const text = document.createRange();
                    text.selectNodeContents(b);
                    return text.getClientRects().length === 1 && text.getBoundingClientRect().width < b.clientWidth;
                });
        }"""), width
        shoot(page, f"header-{width}", theme)
        page.close()


def check_runs(context, _):
    page = open_stats(context, many())
    rows = page.locator(".stats-run")
    keys = "rows => rows.map(r => r.dataset.key)"
    expect(rows).to_have_count(50)
    # The window stays small, and the page scrolls in it.
    asked = page.evaluate("calls.filter(c => c[0] === 'resize').at(-1)[1].height")
    assert asked < 700, asked
    more = page.locator('[data-key="stats-earlier"]')
    for count in (100, 150):
        more.press("Enter")
        expect(rows).to_have_count(count)
        expect(more).to_be_focused()
    asked_for = "calls.filter(c => c[0].startsWith('stats_'))"
    # One question for all open pages, so that no run moves between two answers.
    page.evaluate("calls.length = 0; loadStats()")
    page.wait_for_function("!statsPage.loading")
    assert page.evaluate(asked_for) == [["stats_report", {"period": "day", "provider": None, "pages": 3}]]
    expect(rows).to_have_count(150)
    assert len(set(rows.evaluate_all(keys))) == 150
    page.evaluate("window.failing = 'stats_report'")
    more.click()
    expect(page.locator(".edit-error")).to_contain_text("The database is locked")
    page.evaluate("window.failing = null")
    for count in (200, 250, 300):
        more.press("Enter")
        expect(rows).to_have_count(count)
    expect(more).to_have_count(0)
    expect(rows.nth(250)).to_be_focused()
    assert rows.evaluate_all(keys) == [f"stats-run-{1000 - i}" for i in range(300)]

    provider = page.get_by_role("combobox", name="Provider")
    provider.select_option("codex")
    expect(rows).to_have_count(50)
    expect(provider).to_be_focused()
    # Not so soon after the last click that it counts as the second half of a double click.
    page.wait_for_timeout(450)
    page.locator('[data-key="stats-earlier"]').click()
    expect(rows).to_have_count(100)
    assert page.evaluate("statsPage.report.work.page.runs.every(r => r.provider === 'codex')")
    assert page.evaluate(asked_for)[-1] == ["stats_report", {"period": "day", "provider": "codex", "pages": 2}]
    # One unexpected run, found without leaving the page.
    provider.select_option("antigravity")
    expect(rows).to_have_count(1)
    expect(rows).to_contain_text("Claude had its 5-hour window at 70% or more")
    rows.click()
    expect(page.locator(".stats-details")).to_contain_text("Your first choices could not take it")
    page.close()


def check_reasons(context):
    page = open_stats(context, reasons())
    count = page.evaluate("statsPage.report.work.page.runs.length")
    seen = page.evaluate("data.reports.day.work.page.runs.map(r => [shortReason(r), furtherReason(r) || 'Nothing more', ...(r.why.passed_over || []).map(passedOver)])")
    assert count == min(50, len(seen)) and len(seen) > 45
    for texts in seen:
        for text in texts:
            assert text and text[0].isupper() and "_" not in text and "undefined" not in text and "%%" not in text, texts
    if SHOTS:
        SHOTS.mkdir(parents=True, exist_ok=True)
        (SHOTS / "reasons.txt").write_text("\n\n".join("\n".join(texts) for texts in seen) + "\n")
    page.close()


def elsewhere(context, zone):
    return context.browser.new_context(viewport={"width": 408, "height": 2400}, timezone_id=zone, reduced_motion="reduce",
                                       color_scheme="dark", device_scale_factor=2 if SHOTS else 1)


def check_dates(context, _):
    """The same days everywhere, and a whole Today when the clocks change."""
    for zone in (HOME, "America/New_York", "Pacific/Honolulu", "Pacific/Kiritimati"):
        there = elsewhere(context, zone)
        for day, text in (("2026-12-29", "29 Dec 2026"), ("2027-01-01", "1 Jan 2027")):
            report = example()
            report["work"]["comparison"]["rates_from"] = day
            page = open_stats(there, report)
            page.locator('[data-key="stats-about"]').click()
            expect(page.get_by_role("dialog")).to_contain_text(f"as of {text}.")
            shoot(page, f"about-{day}", zone.split("/")[1])
            page.close()
        there.close()
    # So many hours of Today are over at the reading, and so many it has.
    for zone, now, over, hours in ((HOME, "2026-10-25T23:45", 24.5, 25), (HOME, "2026-03-30T23:45", 23.5, 24),
                                   (HOME, "2026-03-29T23:45", 22.5, 23),
                                   ("America/New_York", "2026-11-01T23:45", 24.5, 25),
                                   ("America/New_York", "2026-03-09T23:45", 23.5, 24),
                                   ("America/New_York", "2026-12-29T23:45", 23.5, 24)):
        there = elsewhere(context, zone)
        report = late_today(zone, now)
        page = open_stats(there, report, {"week": report})
        page.locator('[data-key="stats-week"]').click()
        plot = page.locator('[data-key="stats-limit-codex"]')
        page.wait_for_function("statsPage.report.period === 'week' && !statsPage.loading")
        left = float(plot.locator(".stats-dot").evaluate("d => d.style.left").rstrip("%"))
        assert abs(left - 100 * (6 + over / hours) / 7) < .01, (zone, now, left)
        plot.press("End")
        expect(plot).to_have_attribute("aria-valuetext", re.compile("42% used, pace 60%$"))
        shoot(page, f"late-{now[:10]}", zone.split("/")[1], hover='[data-key="stats-limit-codex"] .stats-dot')
        page.close()
        there.close()


def check_edges(context, mode):
    page = open_stats(context, not_started())
    expect(page.locator(".stats-total")).to_have_text("None")
    shoot(page, "not-started", mode)
    page.close()

    page = open_stats(context, other_peak())
    expect(page.locator(".stats-peak").first).to_have_text("Highest 5-hour use, work")
    shoot(page, "other-peak", mode)
    page.close()
    page = open_stats(context, single())
    expect(page.locator(".stats-peak").first).to_have_text("Highest 5-hour use")
    page.close()

    page = open_stats(context, only_five_hours())
    claude = page.locator(".stats-provider").first
    peak = EXAMPLE["limits"][0]["five_hour_peak"]
    expect(claude.locator(".stats-values")).to_contain_text(f"Highest 5-hour use, {peak['account']}{peak['used']:g}%")
    expect(claude).not_to_contain_text("No readings")
    expect(claude).not_to_contain_text("Weekly")
    shoot(page, "only-five-hours", mode)
    page.close()

    page = open_stats(context, new_reasons())
    rows = page.locator(".stats-run")
    expect(rows.nth(0)).to_contain_text("Claude had the previous try")
    for i, texts in ((1, ["Codex did not have priority"]),
                     (2, ["All were ahead of pace, this one had the most quota left for its time", "Codex was 15% ahead of pace",
                          "Claude was 10% ahead of pace"])):
        rows.nth(i).click()
        for text in texts:
            expect(page.locator(".stats-entry").nth(i)).to_contain_text(text)
        shoot(page, f"new-reason-{i}", mode)
    page.close()

    # Codex has no run. The list of a filter keeps its words until the next answer.
    report = single()
    report["work"]["page"]["runs"][0]["provider"] = "claude"
    report["work"]["providers"][0]["provider"] = "claude"
    page = open_stats(context, report)
    page.evaluate("changeStats({ provider: 'codex' })")
    page.wait_for_function("!statsPage.loading")
    runs = page.locator(".stats-section").last
    expect(runs).to_contain_text("No Codex runs in this period")
    shoot(page, "no-codex-runs", mode)
    page.evaluate("window.wait = new Promise(resolve => { window.go = resolve; }); changeStats({ provider: null })")
    expect(page.get_by_role("combobox", name="Provider")).to_have_value("")
    expect(runs).to_contain_text("No Codex runs in this period")
    expect(runs.locator(".stats-head > .stats-quiet")).to_have_text("0")
    shoot(page, "filter-waits", mode)
    # Hidden while it waits: that answer never comes, so nothing is loading.
    page.evaluate("popupHidden()")
    assert not page.evaluate("statsPage.loading")
    page.evaluate("window.wait = null; go()")
    page.locator("#stats").click()
    expect(page.locator(".stats-run")).to_have_count(1)
    page.close()

    # The opened run is older than the period by now, so Escape hides the popup.
    page = open_stats(context, example())
    page.locator('[data-key="stats-run-3"]').click()
    expect(page.locator(".stats-details")).to_be_visible()
    page.evaluate("""() => {
        const { page } = data.reports.day.work;
        page.runs = page.runs.filter(r => r.id !== 3);
        loadStats();
    }""")
    page.wait_for_function("!statsPage.loading")
    expect(page.locator(".stats-details")).to_have_count(0)
    page.keyboard.press("Escape")
    page.wait_for_function("calls.some(c => c[0] === 'hide')")
    page.close()

    # Newer runs push the opened one to the next page, and it stays open.
    page = open_stats(context, many())
    rows = page.locator(".stats-run")
    page.locator('[data-key="stats-run-951"]').click()
    page.evaluate("""() => {
        const { runs } = data.reports.day.work.page;
        runs.unshift(...[1003, 1002, 1001].map(id => ({ ...runs[0], id })));
        loadStats();
    }""")
    page.wait_for_function("!statsPage.loading")
    expect(rows.first).to_have_attribute("data-key", "stats-run-1003")
    expect(page.locator('[data-key="stats-run-951"]')).to_have_attribute("aria-expanded", "true")
    assert page.evaluate("statsPage.report.work.page.runs.every((r, i) => r.id === 1003 - i)")
    page.close()


def check_pages(context, _):
    """How many pages are open changes only with an answer that has them."""
    open_pages = "[statsPage.pages, statsPage.report.work.page.runs.length]"
    # Ends with a plain value, or evaluate() would wait for the promise.
    wait = "window.wait = new Promise(resolve => { window.go = resolve; }); null;"
    page = open_stats(context, many())
    more = page.locator('[data-key="stats-earlier"]')
    # Asked twice before the answer, which is an error.
    more.focus()
    page.evaluate(wait + "window.failing = 'stats_report'")
    more.press("Enter")
    more.press("Enter")
    page.evaluate("window.wait = null; go()")
    expect(page.locator(".edit-error")).to_be_visible()
    assert page.evaluate(open_pages) == [1, 50]
    page.evaluate("window.failing = null")
    # The same with an answer opens one page.
    page.evaluate(wait)
    more.press("Enter")
    more.press("Enter")
    page.evaluate("window.wait = null; go()")
    page.wait_for_function("!statsPage.loading")
    assert page.evaluate(open_pages) == [2, 100]
    # A refresh that overtakes the question answers it too.
    page.evaluate(wait)
    more.press("Enter")
    page.evaluate("loadStats(); window.wait = null; go()")
    page.wait_for_function("!statsPage.loading")
    assert page.evaluate(open_pages) == [3, 150]
    # Another choice begins with one page, also while the question is open.
    page.evaluate(wait)
    more.press("Enter")
    page.evaluate("changeStats({ provider: 'codex' }); window.wait = null; go()")
    page.wait_for_function("!statsPage.loading")
    assert page.evaluate(open_pages) == [1, 50]
    page.close()

    # Newer runs push the opened one away, and the read that looks for it fails.
    page = open_stats(context, many())
    page.locator('[data-key="stats-run-951"]').click()
    page.evaluate("""async () => {
        const { runs } = data.reports.day.work.page;
        runs.unshift({ ...runs[0], id: 1001 });
        const { invoke } = window.__TAURI__.core;
        window.__TAURI__.core.invoke = (name, args) => {
            if (args?.pages === 2) window.failing = name;
            return invoke(name, args);
        };
        await loadStats();
    }""")
    expect(page.locator("#content .alert")).to_be_visible()
    assert page.evaluate(open_pages) == [1, 50]
    page.close()

    # The last listed run and all before it leave the period while the user asks for more.
    page = open_stats(context, many())
    page.evaluate("data.reports.day.work.page.runs.splice(49)")
    page.locator('[data-key="stats-earlier"]').press("Enter")
    expect(page.locator(".stats-run")).to_have_count(49)
    expect(page.locator(".stats-run").last).to_be_focused()
    page.close()


def plum(context, mode):
    check_pictures(context, ("plum", mode))
    check_failures(context, ("plum", mode))


def blue(context, mode):
    check_pictures(context, ("blue", mode))
    check_failures(context, ("blue", mode))


def behaviour(context, mode):
    check_header(context, mode)
    check_states(context)
    check_graphs(context)
    check_reasons(context)


def run(job):
    """One browser of its own, so that the parts can run at the same time."""
    mode, part = job
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(channel="chrome", args=["--allow-file-access-from-files"])
        # High enough to show the whole page in one picture.
        context = browser.new_context(viewport={"width": 408, "height": 2400}, color_scheme=mode,
                                      device_scale_factor=2 if SHOTS else 1,
                                      timezone_id=HOME, reduced_motion="reduce")
        part(context, mode)
        browser.close()
    assert not problems, problems


if __name__ == "__main__":
    pictures["settings"]()  # built once, before the parts start
    parts = (plum, blue, behaviour, check_keyboard, check_runs, check_edges, check_pages)
    with ProcessPoolExecutor(3) as pool:
        list(pool.map(run, [("dark", check_dates)] + [(mode, part) for part in parts for mode in ("light", "dark")]))
