#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright", "Pillow"]
# ///
"""Exercise the desktop activity picker and dock using Chrome and synthetic runs."""
import runpy
from pathlib import Path

from playwright.sync_api import expect, sync_playwright

pictures = runpy.run_path(str(Path(__file__).with_name("readme-pictures.py")))


def click(page, key):
    page.locator(f'[data-key="{key}"]').click()


def check_theme_event(page):
    root = page.locator("html")
    expect(root).to_have_attribute("data-theme", "plum")
    for theme in ("blue", "plum"):
        page.evaluate("theme => dispatchEvent(new CustomEvent('theme-changed', {detail:theme}))", theme)
        expect(root).to_have_attribute("data-theme", theme)


def check_picker(context, snapshot):
    page_for = pictures["page_for"]
    profiles = snapshot["modes"]["all"][:-1]
    setup = dict(first=True, profiles=profiles, suggested="power", current=profiles[1],
                 providers=snapshot["config"]["providers"], clis=snapshot["swarm"]["clis"])
    page = page_for(context, "onboarding.html", {
        "onboarding_snapshot": setup, "onboarding_check": {"status": "clean", "edits": []}})
    page.evaluate("""() => {
      const host = __TAURI__.core;
      const send = host.invoke;
      host.invoke = (name, args) => {
        if (name === 'onboarding_finish') window.saved = args.card;
        return send(name, args);
      };
    }""")
    page.locator("#next").click()
    page.locator("#next").click()
    check_theme_event(page)
    click(page, "card-dock")
    click(page, "card-left")
    click(page, "dock-hover")
    page.locator("#back").click()
    page.locator("#next").click()
    page.locator("#next").click()
    saved = page.evaluate("window.saved")
    assert saved == dict(card_style="dock_left", live_card=True, dock_hover=True)
    page.close()

    snapshot["config"].update(saved)
    page = page_for(context, "index.html", {"snapshot": snapshot})
    page.evaluate("""() => {
      const host = __TAURI__.core;
      const send = host.invoke;
      host.invoke = async (name, args) => {
        if (name === 'edit_config' && args.edit.op === 'set_theme') {
          (await send('snapshot')).config.theme = args.edit.theme;
        }
        if (name === 'edit_config' && args.edit.op === 'set_card_style') {
          Object.assign((await send('snapshot')).config, args.edit.card);
        }
        return send(name, args);
      };
    }""")
    page.locator("#config").click()
    click(page, "settings")
    root = page.locator("html")
    expect(root).to_have_attribute("data-theme", "plum")
    for theme in ("blue", "plum"):
        click(page, "theme-" + theme)
        expect(root).to_have_attribute("data-theme", theme)
        expect(page.get_by_role("group", name="Theme").get_by_role("button", pressed=True)).to_have_count(1)
        expect(page.locator(f'[data-key="theme-{theme}"]')).to_have_attribute("aria-pressed", "true")
    expect(page.locator('[data-key="card-left"]')).to_have_attribute("aria-pressed", "true")
    click(page, "live-card")
    expect(page.locator(".card-styles")).to_have_count(0)
    click(page, "live-card")
    expect(page.locator('[data-key="dock-hover"]')).to_have_attribute("aria-checked", "true")
    click(page, "card-bubble")
    expect(page.locator('[data-key="card-bubble"]')).to_have_attribute("aria-pressed", "true")
    page.close()
    return saved


def check_dock(context, view, card):
    live = dict(now=pictures["NOW"], groups=[pictures["swarm"](view, 3, "running")],
                card=dict(card, dock_hover=False))
    page = pictures["page_for"](context, "live.html", {"live_snapshot": live, "live_pointed": True})
    handle = page.locator(".dock-handle")
    expect(handle).to_have_text("3")
    check_theme_event(page)
    assert page.locator(".frame").bounding_box()["width"] <= 50
    handle.hover()
    page.wait_for_timeout(450)
    expect(handle).to_be_visible()
    handle.click()
    page.mouse.move(900, 0)
    page.wait_for_timeout(1050)
    page.get_by_role("button", name="Minimize all").click()
    live["groups"][0]["agents"][0]["state"] = "done"
    live["card"] = card
    page.evaluate("data => accept(data)", live)
    expect(handle).to_have_text("2")
    handle.hover()
    expect(page.get_by_text("Pin open", exact=True)).to_be_visible()
    page.mouse.move(900, 0)
    expect(handle).to_be_visible()
    live["card"] = dict(card, card_style="bubble")
    page.evaluate("data => accept(data)", live)
    expect(handle).to_have_count(0)
    page.locator(".pill").click()
    expect(page.locator(".step-mark.done")).to_have_count(1)
    expect(page.locator(".step-mark.running circle")).to_have_count(18)
    expect(page.locator(".tier").first).to_have_text("Frontier")
    expect(page.locator(".effort").first).to_have_text("High effort")
    assert page.locator(".agent").evaluate_all('''rows => {
        const center = node => node.getBoundingClientRect().top + node.offsetHeight / 2;
        return rows.every(row => {
            const tile = row.querySelector(".project-face");
            const face = tile.getBoundingClientRect();
            const logo = tile.querySelector(".provider-badge .logo").getBoundingClientRect();
            const label = row.querySelector(".state-label");
            return Math.abs(center(row) - center(tile)) < 1 && logo.left < face.left && logo.bottom > face.bottom
                && Math.abs(center(label) - center(label.querySelector(".step-mark"))) < 1;
        });
    }''')
    page.get_by_role("button", name="Minimize all").click()
    live["groups"][0]["agents"][1]["state"] = "done"
    page.evaluate("data => accept(data)", live)
    expect(page.locator(".pill")).to_contain_text("1 working")
    page.locator(".pill").click()
    expect(page.locator(".step-mark.done")).to_have_count(2)
    page.close()


if __name__ == "__main__":
    config = pictures["settings"]()
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(channel="chrome", args=["--allow-file-access-from-files"])
        context = browser.new_context(reduced_motion="reduce")
        preferences = check_picker(context, pictures["popup"](config))
        check_dock(context, config, preferences)
        browser.close()
