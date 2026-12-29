#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright", "Pillow"]
# ///
"""Exercise a Saturday reset, combined coverage and reopening the desktop popup."""
from datetime import datetime, timedelta
import json
import runpy
from pathlib import Path

from playwright.sync_api import expect, sync_playwright

pictures = runpy.run_path(str(Path(__file__).with_name("readme-pictures.py")))


def check_early_show(context, snapshot, snapshot_first):
    page = context.new_page()
    _, provider_script = pictures["desktop_data"]()
    page.add_init_script(provider_script)
    page.add_init_script("""{
        let focused = false;
        document.hasFocus = () => focused;
        const snapshot = %s;
        window.__TAURI__ = {
            core: {invoke: async name => {
                if (name === 'snapshot') return snapshot;
                if (name === 'live_output') return {codex: 1830, per_hour: 610};
            }},
            event: {listen: async (name, callback) => {
                window.addEventListener(name, callback);
                if (name === 'snapshot') {
                    if (%s) callback({payload: snapshot});
                    focused = true;
                    window.dispatchEvent(new Event('focus'));
                    window.dispatchEvent(new Event('popup-shown'));
                }
            }}
        };
    }""" % (json.dumps(snapshot), json.dumps(snapshot_first)))
    page.goto((pictures["SITE"] / "index.html").as_uri())
    rate = page.locator(".output-rate")
    expect(rate).to_have_text("610", timeout=2000)
    page.evaluate("""() => {
        bridge.core.invoke = async () => ({claude: 1830, per_hour: 610, partial: true});
    }""")
    expect(rate).to_have_text("≥610", timeout=2000)
    page.close()


def check_pressure(context, snapshot):
    swarm = snapshot["swarm"]
    swarm.update(limits=dict(at_once=12, agents=24, hours=3), capacity=12,
                 pressure=dict(active=420, full_queue=156, peak_queue=5, suggested=13))
    page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
    page.click("#config")
    page.click('[data-key="limits"]')
    expect(page.locator(".pressure-history")).to_contain_text("156 of 420 active minutes")
    advice = page.locator(".capacity-advice")
    expect(advice).to_contain_text("Try 13 slots")
    swarm["pressure"]["suggested"] = 11
    page.evaluate("d => accept(d)", snapshot)
    expect(advice).to_contain_text("Try 11 slots")
    swarm.update(capacity=6, pressure=None)
    page.evaluate("d => accept(d)", snapshot)
    expect(page.locator(".pressure-history")).to_have_count(0)
    expect(page.locator(".agent-limits")).to_contain_text("Current mode uses 6 slots")
    expect(page.get_by_role("spinbutton", name="Agents at once")).to_have_value("12")
    page.close()


def check_activity(context, snapshot):
    snapshot["usage"] = dict(
        days=7, calls=1200, failed=6, enabled=True, text=False, keep_days=90, db_bytes=1200000,
        tools=[dict(tool="swarm_start", calls=10, failed=5), dict(tool="plan", calls=1000, failed=1)]
              + [dict(tool=f"tool_{i}", calls=10, failed=0) for i in range(19)],
        picks=[dict(model="astra", provider="codex", kind="review", count=12),
               dict(model="astra", provider="codex", kind="ui", count=5),
               dict(model="opus", provider="claude", kind="review", count=7)],
        unknown_kinds=[dict(kind="unmapped", calls=1)])
    page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
    def click(key):
        page.locator(f'[data-key="{key}"]').click()

    click("activity")
    panel = page.locator("#panel")
    rows = page.locator(".activity-list .activity-line")
    expect(rows).to_have_count(21)
    expect(rows.first).to_contain_text("Swarm start")
    expect(rows.first).to_contain_text("50.0%")
    assert panel.bounding_box()["height"] <= 586
    click("activity-sort-calls")
    expect(rows.first).to_contain_text("Plan")
    click("activity-failed")
    expect(rows).to_have_count(2)
    page.locator('[data-key="activity-failed"]').press("Enter")
    expect(rows).to_have_count(21)
    page.keyboard.press("Meta+f")
    page.locator(".activity-query").fill("swarm")
    expect(rows).to_have_count(1)
    page.keyboard.press("Escape")
    scroll = page.locator(".activity-list")
    scroll.focus()
    scroll.evaluate("el => el.scrollTop = el.scrollHeight")
    page.wait_for_function("() => activity.scroll > 0")
    page.evaluate("s => accept(s)", snapshot)
    expect(scroll).to_be_focused()
    at_end = "el => el.scrollTop > 0 && el.scrollTop + el.clientHeight >= el.scrollHeight - 1"
    assert scroll.evaluate(at_end)
    click("activity-history")
    expect(page.locator('[data-key="keep-records"]')).to_be_visible()
    click("delete-records")
    expect(page.get_by_role("dialog")).to_be_visible()
    page.keyboard.press("Escape")
    click("back")
    assert scroll.evaluate(at_end)
    click("activity-Models")
    expect(rows).to_have_count(2)
    expect(rows.first).to_contain_text("17")
    rows.first.click()
    expect(rows.first).to_contain_text("Code review")
    click("back")
    click("activity-Tasks")
    expect(rows.first).to_contain_text("19")
    rows.first.click()
    expect(rows).to_have_count(2)
    page.keyboard.press("Escape")
    click("activity-unknown")
    expect(rows.first).to_contain_text("unmapped")
    page.keyboard.press("Escape")
    click("activity-Tools")
    page.set_viewport_size({"width": 320, "height": 480})
    page.evaluate("() => report('Unable to refresh usage')")
    assert panel.evaluate("""node => node.querySelector('main').scrollHeight <= node.querySelector('main').clientHeight
        && [...node.querySelectorAll('.activity-line')].every(e => e.scrollWidth <= e.clientWidth)""")
    page.evaluate("() => report(null)")
    snapshot["usage"].update(tools=[], failed=0, calls=0, enabled=False)
    page.evaluate("s => accept(s)", snapshot)
    expect(scroll).to_contain_text("No activity")
    expect(page.locator(".activity-history")).to_contain_text("Logging off")
    click("back")
    expect(page.locator('[data-key="activity"]')).to_be_visible()
    page.close()


def check_first_reading(context, snapshot):
    snapshot["status"]["providers"] = []
    snapshot["swarm"].update(swarms=[], clis=[dict(cli="codex", state="needs_you", changes=[], notes=[])])
    page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
    hero = page.locator(".usage-hero")
    expect(hero).to_contain_text("No readings yet")
    expect(hero.locator(".output-toggle")).to_be_hidden()
    expect(page.get_by_role("button", name="Refresh usage", exact=True).last).to_be_visible()

    def fits():
        assert hero.evaluate("""node => {
            const rect = selector => node.querySelector(selector).getBoundingClientRect();
            const title = rect('.usage-headline strong');
            const rate = rect('.output-readout');
            const subtitle = rect('p');
            return title.height <= 44 && (!rate.width || title.right < rate.left)
                && title.bottom <= subtitle.top && subtitle.bottom <= node.getBoundingClientRect().top + 90;
        }""")

    fits()
    # Local token counts may arrive before the first provider quota reading.
    page.evaluate("""() => {
        bridge.core.invoke = async name => name === 'live_output'
            ? {codex: 120000, per_hour: 245660, targets: {codex: 245000},
               minutes: [...Array(58).fill(0), 116000, 4000]} : null;
        popupShown();
    }""")
    expect(hero.locator(".output-rate")).to_have_text("245,660")
    fits()
    page.set_viewport_size({"width": 360, "height": 900})
    page.evaluate("() => new Promise(resolve => requestAnimationFrame(() => resolve()))")
    fits()
    hero.locator(".output-toggle").click()
    expect(page.locator(".output-totals")).to_contain_text("120,000 Codex tokens in the last hour")
    expect(page.locator(".output-sources")).to_have_count(0)
    expect(hero.locator(".output-target")).to_have_text("Target ≈245K/h")
    page.close()


def check_local(context, snapshot):
    snapshot["config"] = dict(snapshot["config"], providers=[*snapshot["config"]["providers"],
        dict(name="opencode", installed=True, enabled=True, reserve=0, default_quotas=[], quota_choices=[])])
    status = snapshot["status"]
    local = dict(provider="opencode", state="no_quota", quotas=[])
    status["providers"].append(local)
    for state in ["no_quota", "unknown"]:
        local.update(state=state, reason="no reading yet" if state == "unknown" else "")
        page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
        expect(page.locator(".usage-hero")).to_contain_text("2 plans should last until reset")
        expect(page.locator('[data-key="provider-opencode"]')).to_have_count(0)
        page.locator('[data-key="priority-provider"]').click()
        expect(page.get_by_role("dialog")).to_contain_text("OpenCode")
        page.keyboard.press("Escape")
        page.locator("#config").click()
        page.locator('[data-key="providers"]').click()
        expect(page.locator('[data-key="enable-opencode"]')).to_be_visible()
        expect(page.locator('[data-key="reserve-opencode"]')).to_have_count(0)
        page.close()
    local.update(state="no_quota", reason="")
    status["providers"] = [local]
    page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
    hero = page.locator(".usage-hero")
    expect(hero).to_contain_text("No quota")
    expect(hero).not_to_contain_text("%")
    page.close()


def check_grok(context, snapshot):
    status = snapshot["status"]
    claude = status["providers"][0]
    status["providers"].append(dict(claude, provider="grok", monitor_only=True))
    for key in ("forecasts", "verdicts"):
        snapshot[key].append(dict(snapshot[key][0], provider="grok"))
    page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
    expect(page.locator(".usage-hero")).to_contain_text("2 plans should last until reset")
    row = page.locator('[data-key="provider-grok"]')
    row.hover()
    expect(row).to_contain_text("Grok")
    expect(row).to_contain_text("Monitor only")
    expect(row).to_have_attribute("title", "Est. 67% used at reset")
    expect(row.locator("time")).to_be_visible()
    assert row.evaluate("r => r.scrollWidth <= r.clientWidth")
    page.locator('[data-key="priority-provider"]').click()
    expect(page.get_by_role("dialog")).to_contain_text("Claude")
    expect(page.get_by_role("dialog")).not_to_contain_text("Grok")
    page.keyboard.press("Escape")
    row.click()
    expect(page.locator(".usage-detail")).to_contain_text("Swarmyard tracks Grok usage")
    expect(page.locator(".usage-back img")).to_have_attribute("src", "grok.svg")
    page.locator('[data-key="back"]').click()
    page.locator("#config").click()
    page.locator('[data-key="settings"]').click()
    expect(page.get_by_text("Monitor Grok usage", exact=True)).to_be_visible()
    page.close()

    status["providers"][-1]["monitor_only"] = False
    snapshot["config"].pop("monitor_grok")
    snapshot["together"]["providers"].append("Grok")
    page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
    row = page.locator('[data-key="provider-grok"]')
    row.hover()
    expect(row).not_to_contain_text("Monitor only")
    expect(page.locator(".usage-hero")).to_contain_text("3 plans should last until reset")
    page.locator('[data-key="priority-provider"]').click()
    expect(page.get_by_role("dialog")).to_contain_text("Grok")
    page.keyboard.press("Escape")
    page.locator("#config").click()
    page.locator('[data-key="settings"]').click()
    expect(page.get_by_text("Monitor Grok usage", exact=True)).to_have_count(0)
    page.close()

    snapshot["together"]["providers"].pop()
    status.update(prioritized="grok", priority_state="unavailable")
    for state, reason in [("unknown", "Grok is managed by your team"), ("unavailable", "disabled in config")]:
        status["providers"][-1].update(state=state, reason=reason, quotas=[])
        page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
        expect(page.locator(".usage-hero")).to_contain_text("2 plans should last until reset")
        row = page.locator('[data-key="provider-grok"]')
        row.hover()
        expect(row.locator("..")).to_contain_text(reason)
        expect(row.locator("..")).to_contain_text("Priority paused")
        page.close()


def check_banked(context, snapshot):
    status = snapshot["status"]
    codex = next(p for p in status["providers"] if p["provider"] == "codex")
    claude = next(p for p in status["providers"] if p["provider"] == "claude")
    base = datetime.fromisoformat(status["now"])
    at = lambda minutes: (base + timedelta(minutes=minutes)).isoformat()
    expired_past = at(-60)
    expired_now = at(0)
    soon = at(60 * 5)
    mid = at(60 * 6 + 15)
    used_future = at(60 * 24 + 40)
    redeemed_future = at(60 * 48 + 25)
    later = at(60 * 72 + 50)
    fresh_at = status["now"]

    # Single provider with two eligible credits listed out of order.
    codex.update(state="fresh", reading_taken_at=fresh_at, available_credits=2, credits=[
        dict(id="later", status="available", expires_at=later),
        dict(id="sooner", status="available", expires_at=soon),
    ])
    claude.update(state="fresh", reading_taken_at=fresh_at, available_credits=0, credits=[])
    status["reset_advice"] = []

    page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
    clock_text = lambda ts: page.evaluate("t => clock.format(Date.parse(t))", ts)
    wrap = page.locator(".bank-wrap")
    toggle = wrap.locator(".bank-toggle")
    title = wrap.locator(".bank-title")
    fold = wrap.locator(".bank-fold")
    pace = page.locator("#pace")

    def assert_before_heading():
        expect(wrap).to_be_visible()
        assert wrap.evaluate("""w => {
            const h = document.querySelector('.usage-heading');
            return !!(h && (w.compareDocumentPosition(h) & Node.DOCUMENT_POSITION_FOLLOWING));
        }""")

    def ensure_open():
        if toggle.get_attribute("aria-expanded") != "true":
            toggle.press("Enter")
        expect(toggle).to_have_attribute("aria-expanded", "true")
        expect(fold).to_be_visible()
        expect(page.get_by_role("dialog")).to_have_count(0)

    def assert_order(locator, first, second):
        expect(locator).to_contain_text(first)
        expect(locator).to_contain_text(second)
        text = locator.inner_text()
        assert text.index(first) < text.index(second), f"expected {first!r} before {second!r} in {text!r}"

    def check_tab_badge(expected):
        expect(page.locator("#pace[data-banked]")).to_have_count(0)
        page.locator("#config").click()
        if expected is None:
            expect(page.locator("#pace[data-banked]")).to_have_count(0)
        else:
            expect(pace).to_have_attribute("data-banked", str(expected))
        page.locator("#swarm").click()
        if expected is None:
            expect(page.locator("#pace[data-banked]")).to_have_count(0)
        else:
            expect(pace).to_have_attribute("data-banked", str(expected))
        pace.click()
        expect(page.locator("#pace[data-banked]")).to_have_count(0)

    def update():
        page.evaluate("s => accept(s)", snapshot)

    assert_before_heading()
    expect(toggle).to_have_attribute("aria-expanded", "false")
    expect(title).to_have_text("2 banked resets")
    expect(fold).not_to_be_visible()
    expect(page.locator("#pace[data-banked]")).to_have_count(0)
    toggle.click()
    expect(fold).to_be_visible()
    expect(wrap.locator(".bank-provider")).to_have_count(0)
    assert_order(fold, clock_text(soon), clock_text(later))
    toggle.press("Enter")
    expect(toggle).to_have_attribute("aria-expanded", "false")
    expect(fold).not_to_be_visible()

    # Mixed used, redeemed and expired entries leave only the single eligible credit.
    codex.update(available_credits=4, credits=[
        dict(id="expired-past", status="available", expires_at=expired_past),
        dict(id="expired-now", status="available", expires_at=expired_now),
        dict(id="used", status="used", expires_at=used_future),
        dict(id="redeemed", status="redeemed", expires_at=redeemed_future),
        dict(id="eligible", status="available", expires_at=mid),
    ])
    update()
    expect(title).to_have_text("1 banked reset")
    ensure_open()
    expect(fold).to_contain_text(clock_text(mid))
    for excluded in (expired_past, used_future, redeemed_future):
        expect(fold).not_to_contain_text(clock_text(excluded))
    check_tab_badge(1)

    # No eligible credits hides the strip and clears the badge on other tabs.
    codex.update(available_credits=0, credits=[])
    update()
    expect(wrap).to_have_count(0)
    check_tab_badge(None)

    # Fallback count when the credit list is empty.
    codex.update(available_credits=2, credits=[])
    update()
    assert_before_heading()
    expect(toggle).to_have_attribute("aria-expanded", "false")
    expect(title).to_have_text("2 banked resets")
    ensure_open()
    check_tab_badge(2)

    # Stale provider keeps credit info visible without actionable redeem advice.
    codex.update(state="stale", reading_taken_at=at(-180), available_credits=1, credits=[
        dict(id="stale-reset", status="available", expires_at=mid),
    ])
    status["reset_advice"] = [dict(
        provider="codex", kind="redeem", credit_id="stale-reset", credit_expires_at=mid,
        used_pct=92, resets_at=later, command="swarmyard redeem codex --credit stale-reset",
        message="Redeem credit stale-reset", key="codex:stale-reset:redeem",
    )]
    update()
    expect(wrap.locator(".bank.stale")).to_have_count(1)
    expect(title).to_have_text("1 banked reset")
    ensure_open()
    expect(wrap).not_to_contain_text("swarmyard redeem")
    expect(wrap).not_to_contain_text("Redeem credit")
    expect(wrap).not_to_contain_text("Reset advice")

    # Synthetic Claude credit uses the same provider fields to verify multi-provider
    # nearest-expiry ordering (does not imply Claude supports real reset credits).
    status["reset_advice"] = []
    codex.update(state="fresh", reading_taken_at=fresh_at, available_credits=1, credits=[
        dict(id="codex-soon", status="available", expires_at=soon),
    ])
    claude.update(state="fresh", reading_taken_at=fresh_at, available_credits=1, credits=[
        dict(id="synthetic-claude-later", status="available", expires_at=later),
    ])
    update()
    assert_before_heading()
    expect(wrap.locator(".bank.stale")).to_have_count(0)
    expect(title).to_have_text("2 banked resets")
    ensure_open()
    rows = wrap.locator(".bank-provider")
    expect(rows).to_have_count(2)
    expect(rows.nth(0)).to_contain_text("Codex")
    expect(rows.nth(0)).to_contain_text(clock_text(soon))
    expect(rows.nth(1)).to_contain_text("Claude")
    expect(rows.nth(1)).to_contain_text(clock_text(later))
    check_tab_badge(2)

    # Swapping expiries reverses row order so array/alphabetical order cannot pass.
    codex["credits"][0]["expires_at"] = later
    claude["credits"][0]["expires_at"] = soon
    update()
    ensure_open()
    expect(rows).to_have_count(2)
    expect(rows.nth(0)).to_contain_text("Claude")
    expect(rows.nth(0)).to_contain_text(clock_text(soon))
    expect(rows.nth(1)).to_contain_text("Codex")
    expect(rows.nth(1)).to_contain_text(clock_text(later))

    # Mixed freshness never counts the old balance as available.
    claude["state"] = "stale"
    update()
    expect(title).to_have_text("1 banked reset")
    check_tab_badge(1)
    claude["state"] = "fresh"

    # Advice is tied to both a live credit and the window it describes.
    claude["credits"] = []
    claude["available_credits"] = 0
    codex["credits"] *= 2
    account = codex["quotas"][0]["accounts"][0]
    account.update(used_pct=96, resets_at=soon)
    codex["quotas"].append(dict(quota="five_hour", accounts=[dict(stale=True, resets_at=mid)]))
    status["reset_advice"] = [dict(provider="codex", kind="redeem", credit_id="codex-soon",
        credit_expires_at=later, resets_at=soon, used_pct=96, message="Check before using this reset")]
    update()
    ensure_open()
    expect(title).to_have_text("1 banked reset")
    expect(fold.locator(".bank-how")).to_be_visible()
    expect(fold.locator(".bank-explain")).to_contain_text("96%")
    check_tab_badge(1)
    status["reset_advice"][0].update(kind="expiry", message="Your free reset expires soon")
    update()
    fold.locator(".bank-how").press("Enter")
    expect(fold.locator(".bank-help")).to_have_text("Your free reset expires soon")
    status["reset_advice"][0]["resets_at"] = mid
    update()
    expect(fold.locator(".bank-how")).to_have_count(0)
    status["reset_advice"][0]["resets_at"] = soon
    status["reset_advice"][0]["credit_expires_at"] = expired_now
    update()
    expect(fold.locator(".bank-how")).to_have_count(0)
    status["reset_advice"][0]["credit_expires_at"] = later
    codex["quotas"][0]["accounts"][0]["stale"] = True
    update()
    expect(fold.locator(".bank-how")).to_have_count(0)
    check_tab_badge(None)

    codex["state"] = "unavailable"
    update()
    expect(wrap).to_have_count(0)
    check_tab_badge(None)
    codex["state"] = "fresh"

    # Clearing both providers hides the strip again.
    codex.update(available_credits=0, credits=[])
    claude.update(available_credits=0, credits=[])
    update()
    expect(wrap).to_have_count(0)
    page.close()


def check_delayed_usage(context, snapshot):
    provider = snapshot["status"]["providers"][0]
    provider.update(state="stale", usage_limited=True, reading_taken_at=pictures["timestamp"](-14),
                    reason="using the last known reading, 14m old; newest read failed: GET example returned HTTP 429")
    page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
    row = page.locator('[data-key="provider-claude"]')
    row.hover()
    expect(page.locator(".usage-hero")).to_contain_text("Claude asked us to wait")
    expect(row).to_contain_text("Updated 14m ago")
    expect(row).to_contain_text("% used")
    expect(page.locator(".usage-page .alert")).to_have_count(0)
    expect(row.locator("..")).not_to_contain_text("HTTP")
    row.click()
    expect(page.locator(".usage-detail")).to_contain_text("Updated 14m ago")
    expect(page.locator(".usage-page .alert")).to_have_count(0)
    page.keyboard.press("Escape")
    provider.update(state="unknown", quotas=[], reading_taken_at=pictures["timestamp"](-1))
    page.evaluate("s => accept(s)", snapshot)
    expect(row).to_contain_text("Waiting for usage")
    expect(row).not_to_contain_text("Updated")
    provider.update(usage_limited=False, reason="Sign in again")
    page.evaluate("s => accept(s)", snapshot)
    expect(page.locator(".usage-page .alert")).to_contain_text("Sign in again")
    page.close()


def check_rulers(context, snapshot):
    provider = snapshot["status"]["providers"][0]
    quota = provider["quotas"][0]
    account = quota["accounts"][0]
    page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
    row = page.locator('[data-key="provider-claude"]')
    expect(row.locator(".unit")).to_have_count(7)
    expect(row.locator(".duration-text")).to_have_text("3d 3h left")
    expect(row.locator(".edge-start")).to_have_text("22 Dec 20:55")
    expect(row.locator(".edge-end")).to_have_text("29 Dec 20:55")
    quota["quota"] = "five_hour"
    account["resets_at"] = pictures["timestamp"](120)
    page.evaluate("s => accept(s)", snapshot)
    expect(row.locator(".unit")).to_have_count(5)
    expect(row.locator(".edge-start")).to_have_text("14:55")
    expect(row.locator(".edge-end")).to_have_text("19:55")
    expect(row.locator(".duration-text")).to_have_text("2h left")
    assert row.evaluate("""row => {
        const rect = selector => row.querySelector(selector).getBoundingClientRect();
        const bar = rect('.usage-track'), rail = rect('.window-rail'), dot = rect('.marker');
        return bar.left === rail.left && bar.right === rail.right
            && Math.abs((dot.left + dot.width/2 - rail.left)/rail.width - .6) < .001;
    }""")
    account["stale"] = True
    page.evaluate("s => accept(s)", snapshot)
    expect(row.locator(".window-rail")).to_have_count(0)
    expect(row).to_contain_text("Forecast unavailable")
    account["stale"] = False
    quota.update(monthly=True, quota="weekly")
    page.evaluate("s => accept(s)", snapshot)
    expect(row.locator(".window-rail")).to_have_count(0)
    expect(row.locator(".usage-reset")).to_be_visible()
    page.close()


def check(context, snapshot):
    status = snapshot["status"]
    status["now"] = "2026-12-26T09:33:00Z"
    reset = "2027-01-02T06:21:07Z"
    codex = next(p for p in status["providers"] if p["provider"] == "codex")
    codex["quotas"][0]["accounts"][0].update(used_pct=12, line_pct=1.9, resets_at=reset)
    forecast = next(f for f in snapshot["forecasts"] if f["provider"] == "codex")
    forecast.update(hits_limit_at="2026-12-27T09:06:00Z", basis="window_average", pct_per_day=90)
    page = pictures["page_for"](context, "index.html", {"snapshot": snapshot})
    hero = page.locator(".usage-hero")
    row = page.locator('[data-key="provider-codex"]')
    expect(hero).to_contain_text("On track")
    expect(hero).to_contain_text("2 plans should last until reset")
    page.get_by_role("button", name="About the usage forecast").click()
    expect(page.get_by_role("dialog")).to_contain_text("Each plan uses its own recent pace")
    expect(page.get_by_role("dialog")).to_contain_text("The dot marks the current time")
    page.keyboard.press("Escape")
    expect(row).to_have_attribute("title", "May hit 100% Sun 10:06")
    expect(row.locator("time")).to_have_attribute("title", "Resets Sat 2 Jan 07:21 (in 165h)")
    assert row.evaluate("""row => {
        const color = selector => getComputedStyle(row.querySelector(selector)).color;
        return color('.logo') === color('.usage-track') && row.scrollWidth <= row.clientWidth;
    }""")
    page.evaluate("""() => {
        popupHidden();
        const invoke = bridge.core.invoke;
        window.polls = 0;
        bridge.core.invoke = async (command, args) => {
            if (command !== "live_output") return invoke(command, args);
            window.polls++;
            return {codex: 125000, claude: 75000, minutes: [...Array(58).fill(0), 196000, 4000],
                targets: polls === 1 ? {codex: 200000} : {codex: 200000, claude: 400000},
                per_hour: polls === 1 ? 250000 : 242000};
        };
        popupShown();
    }""")
    toggle = page.get_by_role("button", name="Live output", exact=False)
    expect(toggle).to_have_attribute("aria-expanded", "false")
    rate = toggle.locator(".output-rate")
    expect(toggle).to_contain_text("tokens/h · 3h avg")
    assert page.evaluate("outputTarget({codex: 5, claude: 0, pace_tokens: {claude: 100}, targets: {codex: 10}})") is None
    expect(rate).to_have_text("250,000")
    expect(toggle.locator(".output-target")).to_be_hidden()
    expect(rate).to_have_text("242,000", timeout=1800)
    expect(toggle.locator(".output-target")).to_have_text("Target ≈600K/h")
    assert page.evaluate("shortTarget(600000000)") == "≈600M/h"
    assert rate.evaluate("""n => {
        const rect = n.getBoundingClientRect();
        const hero = n.closest('.usage-hero').getBoundingClientRect();
        return rect.left > hero.left + hero.width / 2 && rect.right <= hero.right && rect.bottom < hero.bottom;
    }""")
    hero.click(position={"x": 290, "y": 45})
    panel = page.locator(".live-output")
    expect(panel).to_contain_text("200,000 tokens in the last hour")
    expect(panel).to_contain_text("4,000 in the last minute")
    expect(panel.locator(".output-chart rect")).to_have_count(60)
    expect(panel.locator(".output-sources")).to_contain_text("125,000")
    expect(panel.locator(".output-sources")).to_contain_text("≈200K/h")
    expect(panel.locator(".output-sources")).to_contain_text("≈400K/h")
    page.evaluate("render()")
    expect(panel).to_be_visible()
    expect(rate).to_have_text("242,000")
    page.keyboard.press("Escape")
    expect(panel).to_have_count(0)
    toggle.press("Enter")
    expect(panel).to_be_visible()
    row.click()
    expect(panel).to_have_count(0)
    expect(page.locator(".usage-detail")).to_contain_text("12.8% of this quota a day")
    page.evaluate("popupHidden()")
    snapshot["together"].update(gap={"from": "2026-12-30T21:57:00Z", "until": reset}, provisional=True)
    page.evaluate("s => accept(s)", snapshot)
    expect(hero).to_contain_text("Still measuring usage")
    snapshot["together"]["provisional"] = False
    page.evaluate("s => accept(s)", snapshot)
    expect(hero).to_contain_text("AI access may pause")
    expect(hero).to_contain_text("Wed 22:57")
    page.evaluate("popupShown()")
    toggle.click()
    expect(hero).to_contain_text("Wed 22:57")
    expect(panel).to_be_visible()
    page.evaluate("popupHidden()")
    expect(panel).to_have_count(0)
    stopped = page.evaluate("polls")
    page.wait_for_timeout(1100)
    assert page.evaluate("polls") == stopped
    page.evaluate("bridge.core.invoke = async () => ({codex: null, claude: null}); popupShown()")
    expect(rate).to_have_text("—")
    toggle.click()
    expect(panel).to_contain_text("No local Codex or Claude Code session logs found.")
    page.locator("#config").click()
    page.locator('[data-key="level-light"]').click()
    page.locator('.picked').first.click()
    remove = page.locator('[data-key="remove"]')
    expect(remove).to_be_visible()
    assert remove.evaluate("""b => b.closest('#panel').getBoundingClientRect().bottom
                                - b.getBoundingClientRect().bottom >= 16""")
    page.evaluate("popupHidden()")
    expect(page.locator("#pace")).to_have_attribute("aria-pressed", "true")
    page.locator("#config").click()
    expect(page.locator('[data-key="level-light"]')).to_be_visible()
    page.close()


if __name__ == "__main__":
    config = pictures["settings"]()
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(channel="chrome", args=["--allow-file-access-from-files"])
        for theme in ("light", "dark"):
            context = browser.new_context(viewport={"width": 408, "height": 900}, color_scheme=theme,
                                          timezone_id="Europe/Bratislava", reduced_motion="reduce")
            check_early_show(context, pictures["popup"](config), snapshot_first=theme == "light")
            check_activity(context, pictures["popup"](config))
            check_pressure(context, pictures["popup"](config))
            check_banked(context, pictures["popup"](config))
            check_rulers(context, pictures["popup"](config))
            check_delayed_usage(context, pictures["popup"](config))
            check(context, pictures["popup"](config))
            check_local(context, pictures["popup"](config))
            check_grok(context, pictures["popup"](dict(config, monitor_grok=True)))
            for palette in ("plum", "blue"):
                check_first_reading(context, pictures["popup"](dict(config, theme=palette)))
            context.close()
        browser.close()
