#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright", "Pillow"]
# ///
"""Exercise provider choices and offers in the desktop pages with synthetic tools."""
import json
import runpy
import sys
from pathlib import Path

from playwright.sync_api import expect, sync_playwright

pictures = runpy.run_path(str(Path(__file__).with_name("readme-pictures.py")))
config = pictures["settings"]()
catalog = pictures["desktop_data"]()[1]
shots = Path(sys.argv[1]) if len(sys.argv) > 1 else None
ready = dict(state="ready", label="ready", checked=True)
codex = dict(name="codex", **ready)
grok = dict(name="grok", **ready)
unsupported = dict(name="grok", state="not_supported", label="found, not supported yet", checked=None)
signed_out = dict(name="grok", state="not_signed_in", label="not signed in", checked=None)


def page_for(context, file, answers, size, supported=False):
    page = context.new_page()
    page.set_viewport_size(dict(width=size[0], height=size[1]))
    page.set_default_timeout(5000)
    page.add_init_script(catalog + """
      if (%s) window.__SWARMYARD_PROVIDERS__.find(p => p.name === 'grok').supported = true;
      window.sent = [];
      window.data = %s;
      window.listeners = {};
      window.__TAURI__ = {event:{listen:async (key,fn)=>{listeners[key]=fn}},core:{invoke:async (name,args) => {
        sent.push([name,args]);
        if (name === 'offer_accept' && window.error) throw error;
        if (name === 'offer_close' || name === 'offer_accept') data.offer_snapshot = null;
        return data[name] ?? null;
      }}};
    """ % (json.dumps(supported), json.dumps(answers)))
    page.goto((pictures["SITE"] / file).as_uri())
    return page


def capture(page, name):
    assert page.evaluate("""() => [...document.querySelectorAll('main, .sheet, .cfg-provider')]
        .every(el => el.scrollWidth <= el.clientWidth + 1)""")
    if shots:
        shots.mkdir(parents=True, exist_ok=True)
        theme = page.evaluate("matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'")
        page.screenshot(path=shots / f"{theme}-{name}.png", animations="disabled")


def setup(context, tools, supported):
    snap = pictures["popup"](config)
    profiles = snap["modes"]["all"][:-1]
    setup = dict(first=True, profiles=profiles, suggested="power", current=profiles[1],
                 providers=config["providers"], tools=tools, clis=[],
                 levels=dict(standard=[dict(provider="grok", name="Example backup")]))
    page = page_for(context, "onboarding.html", {
        "onboarding_snapshot": setup, "onboarding_check": {"status": "clean", "edits": []}},
        (520, 440), supported)
    expect(page.get_by_role("heading", name="Main")).to_be_visible()
    expect(page.get_by_role("heading", name="Also found")).to_be_visible()
    if codex not in tools:
        expect(page.get_by_text("No main provider found", exact=False)).to_be_visible()
    else:
        expect(page.get_by_role("checkbox", name="Use Codex")).to_be_checked()
    tick = page.get_by_role("checkbox", name="Use Grok")
    if not supported:
        expect(tick).to_have_count(0)
        expect(page.get_by_text("Found, not supported yet")).to_be_visible()
        page.get_by_text("Grok", exact=True).scroll_into_view_if_needed()
        capture(page, "unsupported")
    else:
        expect(tick).to_be_checked()
        tick.hover()
        capture(page, "both" if codex in tools else "only")
        if codex in tools:
            page.get_by_role("checkbox", name="Use Codex").focus()
            page.keyboard.press("Tab")
            expect(tick).to_be_focused()
            page.keyboard.press("Space")
            expect(tick).not_to_be_checked()
            page.locator("#next").press("Enter")
            page.locator("#back").press("Enter")
            expect(tick).not_to_be_checked()
    for _ in range(2):
        page.locator("#next").press("Enter")
    expect(page.get_by_text("Example backup", exact=True)).to_have_count(int(codex not in tools))
    page.locator("#next").press("Enter")
    page.wait_for_function("sent.some(([name]) => name === 'onboarding_finish')")
    choices = page.evaluate("sent.find(([name]) => name === 'onboarding_finish')[1].providers")
    assert choices == ({"codex": True, **({"grok": False} if supported else {})}
                       if codex in tools else {"grok": True}), choices
    page.close()


def providers(context):
    snap = pictures["popup"](config)
    snap["tools"] = [dict(name="claude", **ready), codex,
                     dict(name="antigravity", state="update_needed", label="update needed",
                          min_version="2.0", checked=None), unsupported,
                     dict(unsupported, name="opencode"), dict(unsupported, name="kimi")]
    page = page_for(context, "index.html", {"snapshot": snap}, (408, 440))
    page.locator("#more").press("Enter")
    expect(page.locator("#focus-offer")).to_be_hidden()
    page.keyboard.press("Escape")
    page.locator("#config").press("Enter")
    page.locator('[data-key="providers"]').press("Enter")
    expect(page.locator(".cfg-provider")).to_have_count(6)
    expect(page.locator(".cfg-provider").filter(has_text="Grok")).to_contain_text("Found, not supported yet")
    expect(page.locator(".cfg-provider").filter(has_text="Grok").locator("button, input")).to_have_count(0)
    expect(page.get_by_text("Update needed", exact=False)).to_contain_text("2.0")
    page.locator('[data-key="enable-codex"]').hover()
    capture(page, "providers")
    page.evaluate("t => accept({...snapshot, tools:[...snapshot.tools.filter(p=>p.name!=='grok'), t]})", signed_out)
    expect(page.get_by_text("Sign in to Grok.", exact=False)).to_be_visible()
    page.get_by_text("Sign in to Grok.", exact=False).scroll_into_view_if_needed()
    capture(page, "sign-in")
    page.set_viewport_size(dict(width=408, height=120))
    page.locator('[data-key="enable-codex"]').focus()
    page.keyboard.press("Tab")
    reserve = page.locator('[data-key="reserve-codex"]')
    expect(reserve).to_be_focused()
    expect(reserve).to_be_in_viewport(ratio=1)
    capture(page, "small")
    page.set_viewport_size(dict(width=408, height=440))
    page.keyboard.press("Escape")
    page.evaluate("accept({...snapshot, has_offer:true})")
    page.locator("#more").press("Enter")
    review = page.locator("#focus-offer")
    expect(review).to_be_focused()
    page.keyboard.press("Enter")
    page.wait_for_function("sent.some(([name]) => name === 'focus_offer')")
    page.close()


def offer(context, button):
    card = dict(kind="provider", provider="grok", state="ready", id="provider:grok", models=["Example <model>"])
    page = page_for(context, "live.html", {"offer_snapshot": card,
                    "live_snapshot": dict(now=pictures["NOW"], groups=[])}, (436, 320), True)
    expect(page.get_by_text("Add Grok?")).to_be_visible()
    expect(page.locator(".setup")).to_contain_text("xAI")
    expect(page.locator(".setup")).to_contain_text("Example <model>")
    expect(page.locator(".setup model")).to_have_count(0)
    add = page.get_by_role("button", name="Add", exact=True)
    add.hover()
    capture(page, "offer")
    page.get_by_role("button", name="Minimize all").press("Enter")
    expect(page.get_by_role("button", name="Review update")).to_be_visible()
    page.evaluate("listeners['focus-offer']()")
    expect(page.get_by_role("button", name="Ask me later")).to_be_focused()
    page.keyboard.press("Tab")
    page.keyboard.press("Tab")
    expect(add).to_be_focused()
    if button == "Add":
        page.evaluate("window.error = 'Run brew upgrade swarmyard'")
        page.keyboard.press("Enter")
        expect(page.get_by_role("alert")).to_contain_text("brew upgrade swarmyard")
        expect(page.get_by_role("button", name="Ask me later")).to_be_focused()
        capture(page, "upgrade")
        page.evaluate("window.error = null")
        add.press("Enter")
        expect(page.get_by_text("Grok added")).to_be_visible()
        expect(page.get_by_role("button", name="Close", exact=True)).to_be_focused()
        page.evaluate("""() => {
            data.offer_snapshot = {kind:'model', id:'news', name:'New model', company:'Company', why:'Now available.', changes:[]};
            acceptOffer(data.offer_snapshot);
        }""")
        expect(page.get_by_text("Grok added")).to_be_visible()
        page.get_by_role("button", name="Got it").press("Enter")
        expect(page.get_by_text("Company released New model")).to_be_visible()
        expect(page.locator(".notice")).to_have_count(1)
    else:
        for _ in range(1 if button == "Not now" else 2):
            page.keyboard.press("Tab")
        expect(page.get_by_role("button", name=button, exact=True)).to_be_focused()
        page.keyboard.press("Enter")
        expect(page.locator(".notice")).to_have_count(0)
        assert page.evaluate("sent.find(([name]) => name === 'offer_close')[1]") == {
            "id": card["id"], "forGood": button == "No"}
    page.close()


if __name__ == "__main__":
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(channel="chrome", args=["--allow-file-access-from-files"])
        for scheme in ("light", "dark"):
            context = browser.new_context(color_scheme=scheme, reduced_motion="reduce")
            setup(context, [codex, unsupported], False)
            setup(context, [codex, grok], True)
            setup(context, [grok], True)
            providers(context)
            for button in ("Not now", "No", "Add"):
                offer(context, button)
            context.close()
        browser.close()
