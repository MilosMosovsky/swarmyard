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
    expect(row).to_contain_text("May hit 100% Sun 10:06")
    expect(row.locator("time")).to_have_attribute("title", "Resets Sat 2 Jan 07:21 (in 165h)")
    assert row.evaluate("""row => {
        const color = selector => getComputedStyle(row.querySelector(selector)).color;
        return color('.logo') === color('.usage-track') && row.scrollWidth <= row.clientWidth;
    }""")
    row.click()
    expect(page.locator(".usage-detail")).to_contain_text("12.8% of this quota a day")
    page.evaluate("popupHidden()")
    snapshot["together"].update(gap={"from": "2026-12-30T21:57:00Z", "until": reset}, provisional=True)
    page.evaluate("s => accept(s)", snapshot)
    expect(hero).to_contain_text("Early pace")
    snapshot["together"]["provisional"] = False
    page.evaluate("s => accept(s)", snapshot)
    expect(hero).to_contain_text("AI access may pause")
    expect(hero).to_contain_text("Wed 22:57")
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
            context.close()
        browser.close()
