#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright", "Pillow"]
# ///
"""Exercise a Saturday reset, combined coverage and reopening the desktop popup."""
import runpy
from pathlib import Path

from playwright.sync_api import expect, sync_playwright

pictures = runpy.run_path(str(Path(__file__).with_name("readme-pictures.py")))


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
            ? {codex: 120000, per_hour: 245660, targets: {codex: 245000}} : null;
        popupShown();
    }""")
    expect(hero.locator(".output-rate")).to_have_text("245,660")
    fits()
    page.set_viewport_size({"width": 360, "height": 900})
    page.evaluate("() => new Promise(resolve => requestAnimationFrame(() => resolve()))")
    fits()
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
    expect(row).to_contain_text("Est. 67% used at reset")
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
    page.keyboard.press("Escape")
    expect(row).to_contain_text("May hit 100% Sun 10:06")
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
            check(context, pictures["popup"](config))
            check_local(context, pictures["popup"](config))
            check_grok(context, pictures["popup"](dict(config, monitor_grok=True)))
            for palette in ("plum", "blue"):
                check_first_reading(context, pictures["popup"](dict(config, theme=palette)))
            context.close()
        browser.close()
