#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright", "Pillow"]
# ///
"""Exercise the desktop activity picker and dock using Chrome and synthetic runs."""
import re
import runpy
import tempfile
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
                 providers=snapshot["config"]["providers"], tools=[], clis=snapshot["swarm"]["clis"])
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
    expect(handle).to_have_attribute("aria-expanded", "false")
    expect(page.locator(".sheet")).to_have_count(0)
    handle.click()
    page.mouse.move(900, 0)
    expect(page.locator(".sheet")).to_have_count(0)
    handle.click()
    expect(page.locator(".pin")).to_have_text("Pin open")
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
    expect(page.locator(".dock-bubble")).to_have_count(0)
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


def send(page, live):
    page.evaluate("data => dispatchEvent(new CustomEvent('live', {detail:data}))", live)
    for group in live["groups"]:
        assert group["project"] not in page.content()


def live_page(context, live):
    page = pictures["page_for"](context, "live.html", {"live_snapshot": live, "live_pointed": True})
    expect(page.locator(".dock-handle")).to_be_visible()
    page.evaluate("""() => {
      const host = __TAURI__.core;
      const send = host.invoke;
      window.calls = [];
      host.invoke = (name, args) => {
        calls.push({name, args});
        return send(name, args);
      };
    }""")
    return page


def latest(page, command):
    return page.evaluate("cmd => calls.filter(c => c.name === cmd).at(-1)?.args", command)


def screenshot(page, path):
    page.locator(".dock-frame").screenshot(path=path, animations="disabled")


def check_capacity(context, view, card):
    # The six newest swarms are queued. Older workers still own the slots.
    runs = [dict(pictures["swarm"](view, 1, "running"), id=i, name=f"Check {i}") for i in range(12)]
    for run in runs[:6]:
        run.update(planned=4, queued=3, agents=[])
    live = dict(now=pictures["NOW"], groups=runs, card=card, at_once=6)
    page = live_page(context, live)
    handle = page.locator(".dock-handle")
    expect(handle.locator(".working")).to_have_text("6")
    expect(handle.locator(".queue-clock")).to_be_visible()
    expect(handle).to_have_attribute("title", re.compile("18 steps queued"))
    handle.click()
    expect(page.locator(".project-total")).to_have_text("6 of 6 working")
    expect(page.locator(".queue-total")).to_have_text("18 queued")
    expect(page.locator(".project-phase.queued")).to_have_count(6)
    expect(page.locator(".agent-slots .taken")).to_have_count(6)
    expect(page.locator(".queue-note")).to_have_count(0)
    page.locator(".queue-total").focus()
    send(page, dict(live, at_once=5))
    expect(page.locator(".project-total")).to_have_text("6 working, limit 5")
    expect(page.locator(".queue-total")).to_be_focused()
    send(page, dict(live, at_once=8))
    expect(page.locator(".queue-note")).to_contain_text("2 slots open")
    expect(page.locator(".queue-total")).to_have_text("18 queued")
    send(page, live)
    expect(page.locator(".queue-note")).to_have_count(0)
    page.locator(".queue-total").click()
    expect(page.locator(".work")).to_have_count(12)
    expect(page.locator(".work").first.locator(".project-phase.queued")).to_have_count(1)
    expect(page.locator(".queue-total")).to_have_attribute("aria-pressed", "true")
    page.locator(".queue-total").click()
    expect(page.locator(".work")).to_have_count(12)
    page.locator(".group-toggle").nth(6).click()
    expect(page.locator(".empty-run.queued")).to_have_text("3 steps queued for a slot")
    # Pending dependencies and slot waits share a branch, even as the totals change.
    for queued in (2, 1, 3):
        for run in runs[:6]:
            run.update(queued=queued)
        send(page, live)
        expect(page.locator(".empty-run")).to_have_count(2)
        expect(page.locator(".empty-run.queued")).to_have_count(1)
    for run in runs:
        run.update(queued=0)
    send(page, live)
    expect(handle.locator(".indicator")).to_have_attribute("data-state", "bars")
    expect(handle.locator(".queue-clock")).to_have_count(0)
    expect(page.locator(".queue-total")).to_have_count(0)
    page.close()


def check_threshold(context, view, card, output):
    # Same project, four distinct swarms. Agent count and history do not affect density.
    runs = [dict(pictures["swarm"](view, 2, "running"), id=i, name=f"Check {i}") for i in range(1, 5)]
    for run in runs:
        run["agents"][0].update(state="done", confirmed=True, finished_at=pictures["NOW"])
    runs[-1]["name"] = "Review the calendar, the post editor and keyboard navigation"
    live = dict(now=pictures["NOW"], groups=runs[:3], card=card)
    page = live_page(context, live)
    page.locator(".dock-handle").click()
    # Switching from three to four shrinks the list away from the mouse.
    page.locator(".pin").click()
    expanded = page.locator('.group-toggle[aria-expanded="true"]')
    expect(expanded).to_have_count(3)
    expect(page.locator(".work .agent")).to_have_count(3)
    fold = page.locator(".fold").first
    expect(fold.locator(".agent-pile")).to_have_count(1)
    fold.click()
    send(page, live)
    expect(fold).to_have_attribute("aria-expanded", "true")
    fold.click()
    screenshot(page, output / "three.png")
    live["groups"] = runs
    send(page, live)
    expect(expanded).to_have_count(0)
    expect(page.locator(".group-toggle .agent-face")).to_have_count(4)
    expect(page.locator(".project-phase.running")).to_have_text(["1 working"] * 4)
    title = page.locator(".project-title").last
    assert title.evaluate("""node => node.scrollWidth <= node.clientWidth
        && node.clientHeight > parseFloat(getComputedStyle(node).lineHeight)""")
    expect(page.locator(".project-folder")).to_have_text(["shop-api"] * 4)
    expect(page.locator(".group-toggle > .glyph:first-child")).to_have_count(4)
    screenshot(page, output / "four.png")
    toggles = page.locator(".group-toggle")
    toggles.first.click()
    expect(expanded).to_have_count(1)
    expect(expanded.locator(".project-stats")).to_have_count(0)
    toggles.nth(1).click()
    send(page, live)
    expect(expanded).to_have_count(1)
    expect(toggles.nth(1)).to_have_attribute("aria-expanded", "true")
    runs[-1].update(state="done", finished_at=pictures["NOW"])
    for agent in runs[-1]["agents"]:
        agent.update(state="done", confirmed=True, finished_at=pictures["NOW"])
    send(page, live)
    expect(page.locator(".work .agent")).to_have_count(3)
    live["groups"] = runs[:2]
    send(page, live)
    expect(expanded).to_have_count(2)
    page.close()


def check_list(context, view, card, output, reduced):
    group = pictures["swarm"](view, 6, "running")
    group["agents"].append(dict(group["agents"][0], id=7, state="failed", title="Verify the release",
                                finished_at=pictures["NOW"]))
    group["name"] += " in " + group["project"]
    group["agents"][1]["title"] += " in " + group["project"]
    long_name = "Astra International " + "LongModelVersion" * 4
    group["agents"][2].update(model=long_name, level=None, effort=None)
    group["agents"][3].update(level="standard", effort="")
    group["agents"][4].pop("level")
    live = dict(now=pictures["NOW"], groups=[group], card=card)
    page = live_page(context, live)
    handle = page.locator(".dock-handle")
    mounted = handle.element_handle()
    sheet = page.locator(".sheet")
    rows = page.locator(".agent")
    expect(handle.locator(".working")).to_have_text("6")
    expect(handle.locator(".indicator")).to_have_text("!")
    assert handle.bounding_box()["width"] == 40 and handle.bounding_box()["height"] == 70
    assert page.locator(".frame").bounding_box()["width"] <= 50
    start = handle.bounding_box()
    handle.hover()
    page.wait_for_timeout(70)
    page.mouse.move(640, 0)
    page.wait_for_timeout(330)
    expect(sheet).to_have_count(0)
    handle.hover()
    expect(handle).to_have_attribute("aria-expanded", "true")
    expect(sheet).to_be_visible()
    page.wait_for_timeout(340)
    expect(rows).to_have_count(7)
    expect(rows.nth(6)).to_contain_text("Verify the release")
    expect(rows.nth(6).locator(".state-label")).to_have_text("Failed")
    expect(rows.first.locator(".model strong")).to_have_text(group["agents"][0]["model"])
    # Hover alone must reveal the tier, versioned model name and effort.
    agent = rows.nth(1)
    expect(agent).to_have_attribute("aria-expanded", "false")
    expect(agent.locator(".tier")).to_be_visible()
    expect(agent.locator(".tier")).to_have_text("Frontier")
    expect(agent.locator(".model strong")).to_have_text(group["agents"][1]["model"])
    expect(agent.locator(".effort")).to_be_visible()
    expect(agent.locator(".effort")).to_have_text("High")
    long_row = rows.nth(2)
    expect(long_row.locator(".model strong")).to_have_text(long_name)
    assert long_row.evaluate("""row => {
        const model = row.querySelector('.model strong');
        const details = row.querySelector('.model-details');
        const status = row.querySelector('.state');
        return !row.matches(':hover') && model.scrollWidth <= model.clientWidth + 1
            && model.scrollHeight <= model.clientHeight + 1
            && model.getBoundingClientRect().bottom <= details.getBoundingClientRect().top
            && details.getBoundingClientRect().bottom <= row.getBoundingClientRect().bottom
            && row.querySelector('.model').getBoundingClientRect().right <= status.getBoundingClientRect().left;
    }""")
    for index, tier, effort in [(2, "Level unknown", "Effort unknown"),
                                (3, "Mid", "Effort unknown"), (4, "Level unknown", "High")]:
        row = rows.nth(index)
        expect(row).to_have_attribute("aria-expanded", "false")
        for selector, text in [(".tier", tier), (".effort", effort)]:
            expect(row.locator(selector)).to_be_visible()
            expect(row.locator(selector)).to_have_text(text)
            expect(row).to_have_accessible_name(re.compile(re.escape(text)))
        if tier == "Level unknown":
            expect(row.locator(".strength")).to_have_count(0)
    agent.click()
    expect(agent.locator(".effort")).to_be_visible()
    expect(rows.nth(1).locator(".timed")).to_be_visible()
    assert rows.nth(1).locator(".logo").evaluate("n => n.offsetWidth") == 16
    assert group["project"] not in page.content()
    assert handle.bounding_box() == start
    box = sheet.bounding_box()
    left = card["card_style"] == "dock_left"
    gap = box["x"] - start["x"] - 40 if left else start["x"] - box["x"] - box["width"]
    assert gap == 8 and box["width"] == 408
    page.mouse.move(start["x"] + (44 if left else -4), start["y"] + 35)
    page.wait_for_timeout(430)
    expect(sheet).to_be_visible()
    rows.nth(1).hover()
    row = rows.nth(1).element_handle()
    group["agents"][2].update(state="done", confirmed=True, finished_at=pictures["NOW"])
    send(page, live)
    assert mounted.evaluate("node => node.isConnected && node.getAttribute('aria-expanded') === 'true'")
    # The list is centred, so its new height moves the rows and the pointer can be on the next one.
    assert row.evaluate("node => node.isConnected")
    expect(page.locator(".agent:hover")).to_have_count(1)
    assert page.locator(".dock-bubble").count() == 0
    expect(page.locator(".agent.inspecting")).to_have_count(1)
    expect(page.locator(".dock-highlight")).to_be_visible()
    animations = page.locator(".step-mark circle").evaluate_all(
        "dots => dots.filter(dot => getComputedStyle(dot).animationName !== 'none').length")
    assert animations == (0 if reduced else 45)
    if reduced:
        assert page.evaluate("document.getAnimations().length") == 0
    page.wait_for_timeout(230)
    screenshot(page, output / "hover.png")
    page.mouse.move(640, 0)
    page.wait_for_timeout(150)
    handle.hover()
    page.wait_for_timeout(290)
    expect(handle).to_have_attribute("aria-expanded", "true")
    page.mouse.move(640, 0)
    page.wait_for_timeout(440)
    expect(handle).to_have_attribute("aria-expanded", "false")
    handle.hover()
    page.get_by_role("button", name="Pin open", exact=True).click()
    page.mouse.move(640, 0)
    page.wait_for_timeout(430)
    expect(sheet).to_be_visible()
    page.get_by_role("button", name="Unpin", exact=True).click()
    expect(page.locator(".pin")).to_have_text("Pin open")
    handle.click()
    expect(page.locator(".pin")).to_have_text("Pin open")
    page.locator(".fold").click()
    expect(rows).to_have_count(7)
    page.locator(".fold").click()
    expect(rows).to_have_count(6)
    rows.first.click()
    assert not latest(page, "live_open")
    page.locator(".view-run").click()
    assert latest(page, "live_open") == dict(kind="swarm", id=group["id"])
    page.get_by_role("button", name="Turn off card").click()
    expect(page.get_by_role("dialog")).to_be_visible()
    page.keyboard.press("Escape")
    expect(page.get_by_role("dialog")).to_be_hidden()
    expect(sheet).to_be_visible()
    page.keyboard.press("Escape")
    expect(handle).to_be_focused()
    expect(sheet).to_have_count(0)
    assert latest(page, "live_resize")["width"] <= 50
    page.close()


def watch_motion(page):
    """Record what really moves: CSS starts, WAAPI starts and the sheet's painted frames."""
    page.evaluate("""() => {
      window.starts = {flutter:0, ripple:0};
      window.reveals = 0;
      window.frames = {open:new Set(), closing:new Set()};
      addEventListener('animationstart', e => { if (e.animationName in starts) starts[e.animationName]++; }, true);
      const animate = Element.prototype.animate;
      Element.prototype.animate = function(...args) {
        if (this.matches('.sheet, .sheet *')) reveals++;
        return animate.apply(this, args);
      };
      const sample = () => {
        const sheet = document.querySelector('.sheet');
        if (sheet) {
          const open = document.querySelector('.dock-handle').getAttribute('aria-expanded') === 'true';
          const {clipPath, opacity, transform} = getComputedStyle(sheet);
          frames[open ? 'open' : 'closing'].add([clipPath, opacity, transform].join());
        }
        requestAnimationFrame(sample);
      };
      sample();
    }""")


def motion_seen(page):
    return page.evaluate("({...starts, reveals, open:frames.open.size, closing:frames.closing.size})")


def check_native_hover(context, view, card, reduced):
    """An inactive macOS window gets no DOM hover. Only live_pointed tells where the pointer is."""
    group = pictures["swarm"](view, 3, "running")
    live = dict(now=pictures["NOW"], groups=[group], card=dict(card, dock_hover=False))
    page = live_page(context, live)
    # Never use page.mouse, hover() or Locator.click() here: they would create the missing events.
    page.evaluate("""() => {
      const host = __TAURI__.core;
      const send = host.invoke;
      window.pointer = null;
      window.polls = 0;
      // The window keeps its docked edge and vertical center when it changes size.
      host.invoke = async (name, args) => {
        if (name !== 'live_pointed') return send(name, args);
        polls++;
        if (!pointer) return null;
        const left = document.body.dataset.dock === 'left';
        return [left ? pointer.inset : innerWidth - pointer.inset, innerHeight / 2 + pointer.down,
          innerWidth, innerHeight];
      };
    }""")
    watch_motion(page)
    rest = dict(width=48, height=78)
    page.set_viewport_size(rest)
    handle = page.locator(".dock-handle")
    sheet = page.locator(".sheet")

    def point(target=None, inset=None):
        if target:
            page.evaluate("""node => {
              const box = node.getBoundingClientRect();
              const x = box.x + box.width / 2;
              pointer = {inset: document.body.dataset.dock === 'left' ? x : innerWidth - x,
                down: box.y + box.height / 2 - innerHeight / 2};
            }""", target.element_handle())
        else:
            page.evaluate("pointer => window.pointer = pointer", inset and dict(inset=inset, down=0))

    def away(ms, back):
        # Time it in the page, so a slow test runner cannot stretch it.
        page.evaluate("""([ms, back]) => new Promise(done => {
          const here = pointer;
          pointer = back ? null : {inset:24, down:0};
          setTimeout(() => { pointer = back ? here : null; done(); }, ms);
        })""", [ms, back])

    def opened(value):
        expect(handle).to_have_attribute("aria-expanded", str(value).lower(), timeout=1500)

    def fit():
        page.wait_for_function("calls.some(c => c.name === 'live_resize' && c.args.width > 400)")
        page.set_viewport_size(latest(page, "live_resize"))

    def leave():
        point()
        opened(False)
        expect(sheet).to_have_count(0, timeout=1500)
        page.wait_for_function("calls.filter(c => c.name === 'live_resize').at(-1).args.width <= 50")
        page.set_viewport_size(rest)

    # Without Open on hover the handle responds, but the list waits for a click.
    point(handle)
    expect(page.locator(".dock-handle.pointed")).to_have_count(1)
    page.wait_for_timeout(700)
    opened(False)
    expect(sheet).to_have_count(0)
    point()
    expect(page.locator(".pointed")).to_have_count(0)
    live["card"] = card
    send(page, live)

    # A fast crossing does not open it.
    away(120, back=False)
    page.wait_for_timeout(500)
    opened(False)
    assert motion_seen(page)["open"] == 0

    page.evaluate("Object.assign(starts, {flutter:0, ripple:0})")
    point(handle)
    opened(True)
    expect(sheet).to_be_visible()
    fit()
    assert not page.evaluate("document.querySelector('.dock-handle').matches(':hover')")
    page.wait_for_timeout(850)
    expect(sheet).to_be_in_viewport(ratio=1)
    seen = motion_seen(page)
    if reduced:
        assert seen == dict(flutter=0, ripple=0, reveals=0, open=1, closing=0), seen
        assert page.evaluate("document.getAnimations().length") == 0
    else:
        assert seen["flutter"] == 2 and seen["ripple"] == 0, seen
        assert handle.evaluate("""node => node.getAnimations({subtree:true})
            .filter(a => a.animationName === 'ripple' && a.playState === 'running').length""") == 5
        assert seen["reveals"] > 0 and seen["open"] > 4, seen

    # An update under a resting pointer keeps the list and replays nothing.
    mounted = sheet.element_handle()
    group["agents"][0].update(state="done", confirmed=True, finished_at=pictures["NOW"])
    send(page, live)
    expect(handle.locator(".working")).to_have_text("2")
    page.wait_for_timeout(500)
    opened(True)
    assert mounted.evaluate("node => node.isConnected")
    assert motion_seen(page) == seen, (seen, motion_seen(page))

    # The gap holds the list open, and rows respond without DOM events.
    box, bounds = handle.bounding_box(), sheet.bounding_box()
    width = page.viewport_size["width"]
    middle = (box["x"] + box["width"] + bounds["x"]) / 2 if card["card_style"] == "dock_left" \
        else width - (bounds["x"] + bounds["width"] + box["x"]) / 2
    point(inset=middle)
    page.wait_for_timeout(600)
    opened(True)
    row = page.locator(".agent").nth(1)
    point(row)
    expect(page.locator(".agent.pointed.inspecting")).to_have_count(1)
    assert row.evaluate("node => node.matches('.pointed.inspecting')")
    expect(page.locator(".dock-highlight.active")).to_have_count(1)

    # Slipping off briefly keeps it. Staying away closes it.
    away(150, back=True)
    page.wait_for_timeout(600)
    opened(True)
    assert motion_seen(page)["reveals"] == seen["reveals"]
    leave()
    closing = motion_seen(page)["closing"]
    assert closing <= 1 if reduced else closing > 3, closing

    # Hover and click open the same transient sheet. Only Pin open holds it.
    point(handle)
    opened(True)
    fit()
    handle.evaluate("node => node.click()")
    expect(page.locator(".pin")).to_have_text("Pin open")
    leave()
    point(handle)
    opened(True)
    fit()
    page.locator(".pin").evaluate("node => node.click()")
    expect(page.locator(".pin")).to_have_text("Unpin")
    point()
    page.wait_for_timeout(650)
    opened(True)
    point(handle)
    page.wait_for_timeout(200)
    # A scripted click leaves keyboard focus behind, which rightly holds the list open.
    handle.evaluate("node => { node.click(); node.blur(); }")
    opened(False)
    page.wait_for_timeout(700)
    opened(False)
    expect(sheet).to_have_count(0)
    page.set_viewport_size(rest)
    point()
    expect(page.locator(".pointed")).to_have_count(0)
    point(handle)
    opened(True)
    fit()
    leave()
    page.close()


def check_activity(context, view, card, output):
    group = pictures["swarm"](view, 3, "running")
    now = pictures["NOW"]
    first, join, other = group["agents"]
    first.update(started_at=now)
    join.update(state="waiting", started_at=None)
    other.update(state="waiting", started_at=None)
    live = dict(now=now, groups=[group], card=card)
    page = live_page(context, live)
    handle = page.locator(".dock-handle")
    initial = handle.bounding_box()
    mounted = handle.element_handle()
    bubbles = page.locator(".dock-bubble")
    expect(bubbles).to_have_count(0)
    page.clock.install(time="2026-12-26T16:55:00Z")
    page.clock.pause_at("2026-12-26T16:55:01Z")
    join.update(state="running", started_at=pictures["timestamp"](-.25))
    send(page, live)
    expect(bubbles).to_have_count(1)
    expect(bubbles.locator(".join-line")).to_have_text(join["model"] + " High joined the swarm")
    expect(page.locator("#dock-news")).to_contain_text("joined the swarm")
    assert bubbles.bounding_box()["width"] == 320 and bubbles.bounding_box()["height"] == 40
    assert bubbles.locator(".event-logo .glyph").bounding_box()["height"] == 14
    assert handle.bounding_box() == initial
    send(page, live)
    expect(bubbles).to_have_count(1)
    join.update(state="done", confirmed=False, finished_at=now)
    send(page, live)
    expect(bubbles).to_have_count(1)
    join.update(confirmed=True)
    send(page, live)
    expect(page.locator(".finished")).to_have_text(join["model"] + " finished in 15s")
    join.update(state="running", finished_at=None)
    send(page, live)
    join.update(state="done", finished_at=now)
    send(page, live)
    expect(bubbles).to_have_count(2)
    chat = dict(id=19, run_id=55, started_at=now, last_at=now, replier=None, messages=1,
                body="PRIVATE MESSAGE", **{"from": first["id"]})
    group.update(chat=chat)
    send(page, live)
    expect(bubbles).to_have_count(3)
    chat_button = page.locator(".dock-bubble.chat")
    expect(chat_button).to_have_text(first["model"] + " started a group chat")
    original_chat = chat_button.element_handle()
    chat.update(messages=2)
    send(page, live)
    expect(chat_button).to_contain_text("started a group chat")
    expect(chat_button.locator(".messages")).to_have_count(0)
    chat.update(replier=join["id"], messages=3)
    send(page, live)
    expect(chat_button).to_contain_text(first["model"] + " and " + join["model"] + " are chatting")
    expect(chat_button.locator(".logo")).to_have_count(2)
    chat.update(messages=4)
    send(page, live)
    expect(chat_button.locator(".messages")).to_have_text("4")
    assert chat_button.locator(".event-label").evaluate(
        "label => label.scrollHeight <= label.clientHeight && label.scrollWidth <= label.clientWidth")
    assert original_chat.evaluate("node => node.isConnected")
    chat_button.hover()
    held = chat_button.bounding_box()
    page.clock.run_for(5200)
    expect(bubbles).to_have_count(3)
    expect(handle).to_have_attribute("aria-expanded", "false")
    job = dict(id=69, agent_id=first["id"], provider="codex", model="Advisor", started_at=now,
               question="PRIVATE QUESTION")
    group.update(advising=[job])
    send(page, live)
    expect(bubbles).to_have_count(3)
    expect(page.locator(".advising")).to_have_text("Advisor is advising " + first["model"])
    assert held == chat_button.bounding_box()
    assert handle.bounding_box() == initial
    assert mounted.evaluate("node => node.isConnected")
    assert "PRIVATE" not in page.content() and first["title"] not in page.content()
    assert bubbles.evaluate_all("""buttons => buttons.every((button, i) => {
      const first = buttons[0].getBoundingClientRect();
      return button.getBoundingClientRect().y === first.y + 48*i &&
        button.querySelector('.event-label').getBoundingClientRect().x === first.x + 56;
    })""")
    screenshot(page, output / "activity.png")
    page.mouse.move(640, 0)
    screenshot(page, output / "centered.png")
    chat_button.hover()
    group.update(advising=[])
    send(page, live)
    expect(page.locator(".advising")).to_have_count(0)
    group.update(advising=[job])
    send(page, live)
    expect(page.locator(".advising")).to_have_count(0)
    page.mouse.move(640, 0)
    page.clock.run_for(2900)
    expect(bubbles).to_have_count(2)
    page.clock.run_for(150)
    expect(bubbles).to_have_count(1)
    page.clock.run_for(650)
    expect(bubbles).to_have_count(0)
    assert latest(page, "live_resize")["width"] <= 50
    other.update(state="running", started_at=now)
    send(page, live)
    bubbles.focus()
    page.clock.run_for(5200)
    expect(bubbles).to_have_count(1)
    page.keyboard.press("Escape")
    expect(bubbles).to_have_count(0)
    expect(handle).to_be_focused()
    join.update(state="running", started_at=pictures["timestamp"](-.2), finished_at=None)
    send(page, live)
    page.clock.run_for(4700)
    expect(bubbles).to_have_count(1)
    page.clock.run_for(120)
    expect(bubbles).to_have_count(0)
    chat.update(messages=5)
    send(page, live)
    chat_button.click()
    assert latest(page, "live_open") == dict(kind=group["kind"], id=group["id"])
    expect(bubbles).to_have_count(0)
    group.update(advising=[dict(job, id=70)])
    send(page, live)
    page.locator(".advising").click()
    expect(handle).to_have_attribute("aria-expanded", "true")
    expect(page.locator(".agent").first).to_be_focused()
    expect(page.locator(".pin")).to_have_text("Pin open")
    expect(bubbles).to_have_count(0)
    page.keyboard.press("Escape")
    join.update(state="done", confirmed=True, finished_at=now)
    send(page, live)
    page.locator(".dock-bubble.finished").click()
    expect(page.locator(".agent").last).to_be_focused()
    page.get_by_role("button", name="Minimize all").click()
    chat.update(messages=6)
    send(page, live)
    expect(bubbles).to_have_count(0)
    page.close()


def check_seeding(context, view, card):
    # Without a paused clock, count bubbles at once: expect() would outlast a wrong one.
    group = pictures["swarm"](view, 2, "running")
    now = pictures["NOW"]
    group.update(kind="run", chat=dict(id=4, run_id=7, messages=1, started_at=now, last_at=now,
                                       replier=None, **{"from": 0}),
                 advising=[dict(id=33, agent_id=0, provider="codex", model="Advisor", started_at=now)])
    live = dict(now=now, groups=[group], card=card)
    page = live_page(context, live)
    bubbles = page.locator(".dock-bubble")
    assert bubbles.count() == 0
    first, second = group["agents"]
    first.update(state="done", finished_at=now)
    second.update(state="failed", confirmed=True, finished_at=now)
    group.update(state="done", finished_at=now)
    send(page, live)
    assert bubbles.count() == 0
    group.update(state="running", finished_at=None)
    group["agents"] = []
    send(page, live)
    assert bubbles.count() == 0
    group["agents"] = [dict(first, id=8, state="running", started_at=pictures["timestamp"](-1))]
    send(page, live)
    assert bubbles.count() == 0
    group["agents"].append(dict(first, id=9, state="running", started_at=now))
    live["card"] = dict(card, dock_hover=not card["dock_hover"])
    send(page, live)
    send(page, live)
    assert bubbles.count() == 0
    group["agents"].append(dict(first, id=10, state="running", started_at=now))
    send(page, live)
    expect(bubbles.locator(".join-line")).to_have_text(first["model"] + " High joined the run")
    bubbles.click()
    expect(page.locator(".agent").last).to_be_focused()
    page.keyboard.press("Escape")
    more = pictures["swarm"](view, 6, "running")
    more.update(id=45, project="/code/tools", project_name="tools")
    live["groups"].append(more)
    send(page, live)
    page.locator(".dock-handle").click()
    expect(page.locator(".work")).to_have_count(2)
    expect(page.locator(".project-phase.running")).to_have_count(0)
    for work, count in zip(page.locator(".work").all(), [3, 6], strict=True):
        expect(work.locator(".agent")).to_have_count(count)
    page.get_by_role("button", name="Close Audit the login in tools").click()
    expect(page.locator(".work")).to_have_count(1)
    expect(page.locator(".project-total")).to_have_text("3 agents working")
    page.keyboard.press("Escape")
    group["agents"].extend(dict(first, id=i, state="running", started_at=now) for i in range(11, 16))
    send(page, live)
    bubbles.last.click()
    expect(page.locator(".agent")).to_have_count(8)
    expect(page.locator(".agent").last).to_be_focused()
    focused = page.locator(".agent").last.element_handle()
    live["groups"].append(dict(group, id=85, name="Review next update", agents=[dict(first, id=25)]))
    send(page, live)
    expect(page.locator(".work")).to_have_count(2)
    assert focused.evaluate("node => document.activeElement === node")
    assert page.locator(".work + .work").evaluate("""work => {
        const divider = work.getBoundingClientRect().top;
        const last = work.previousElementSibling.lastElementChild.getBoundingClientRect();
        const first = work.firstElementChild.getBoundingClientRect();
        return divider - last.bottom >= 4 && first.top - divider >= 5;
    }""")
    assert page.locator(".goal, .name, .agent").evaluate_all("""rows => rows.every(row => {
        const style = getComputedStyle(row);
        return parseFloat(style.paddingLeft) >= 9 && parseFloat(style.paddingRight) >= 9;
    })""")
    page.set_viewport_size(dict(width=464, height=260))
    page.locator(".sheet").evaluate("node => node.scrollTop = 90")
    send(page, live)
    assert page.locator(".sheet").evaluate("node => node.scrollTop") == 90
    page.close()


def check_feed(context, view, card):
    now, ago = pictures["NOW"], pictures["timestamp"]
    group = pictures["swarm"](view, 5, "running")
    group.update(kind="run")
    agents = group["agents"]
    for i, agent in enumerate(agents):
        agent.update(state="waiting", started_at=None, model=f"Model {i}")
    agents[4].update(state="running", started_at=ago(-5))
    chat = dict(id=2, run_id=2, started_at=ago(-1), last_at=ago(-1), replier=None, messages=1,
                **{"from": agents[4]["id"]})
    group["chat"] = chat
    live = dict(now=now, groups=[group], card=card)
    page = live_page(context, live)
    handle = page.locator(".dock-handle")
    bubbles = page.locator(".dock-bubble")
    news = page.locator("#dock-news")

    # A merged group falls back to an older run's chat, where nothing was said now.
    older = dict(chat, id=1, run_id=1, started_at=ago(-2), last_at=ago(-2))
    group["chat"] = older
    live["now"] = ago(.1)
    send(page, live)
    assert bubbles.count() == 0
    live["now"] = ago(.2)
    older.update(messages=2, last_at=live["now"])
    send(page, live)
    expect(bubbles).to_have_count(1)
    page.keyboard.press("Escape")

    # Only the bubbles that are shown are announced.
    for i, agent in enumerate(agents[:4]):
        agent.update(state="running", started_at=ago(-.2 + i * .05))
    send(page, live)
    expect(bubbles).to_have_count(3)
    for i in (1, 2, 3):
        expect(news).to_contain_text(f"Model {i} High joined")
    expect(news).not_to_contain_text("Model 0")
    page.keyboard.press("Escape")

    # A question opens the list without a pin or a peek.
    expect(handle).to_have_attribute("aria-expanded", "false")
    page.evaluate("acceptSetup({fresh:true, clis:[]})")
    expect(page.locator("#dock-list")).to_be_visible()
    expect(handle).to_have_attribute("aria-expanded", "true")
    expect(handle).not_to_have_class("dock-handle open")
    expect(page.locator(".group-toggle")).to_have_count(0)
    page.locator(".notice .close").click()
    expect(page.locator("#dock-list")).to_be_hidden()
    expect(handle).to_have_attribute("aria-expanded", "false")

    # The highlight stays inside a scrolled list.
    page.set_viewport_size(dict(width=464, height=260))
    handle.click()
    expect(handle).to_have_class("dock-handle open")
    sheet = page.locator(".sheet")
    for edge, index in (("top", 1), ("bottom", 4)):
        row = page.locator(".agent").nth(index)
        page.mouse.move(900, 0)
        row.evaluate("""(row, edge) => {
          const sheet = row.closest('.sheet');
          sheet.scrollTop += row.getBoundingClientRect()[edge] - sheet.getBoundingClientRect()[edge]
            + (edge === 'top' ? 1 : -1) * row.offsetHeight / 2;
        }""", edge)
        area, box = sheet.bounding_box(), row.bounding_box()
        assert box["y"] < area["y"] if edge == "top" else box["y"] + box["height"] > area["y"] + area["height"]
        y = area["y"] + 8 if edge == "top" else area["y"] + area["height"] - 8
        page.mouse.move(box["x"] + box["width"] / 2, y)
        expect(page.locator(".dock-highlight.active")).to_have_count(1)
        page.wait_for_timeout(300)
        light = page.locator(".dock-highlight").bounding_box()
        assert light["y"] >= area["y"] - .5, (edge, light, area)
        assert light["y"] + light["height"] <= area["y"] + area["height"] + .5, (edge, light, area)
    page.close()


def check_groups(context, view, card, output):
    """Agents that a session started one by one: some for one job, one on its own."""
    now = pictures["NOW"]
    job = pictures["swarm"](view, 3, "running")
    job.update(id=31, name="Checkout research", solo=True, grouped=True, folders=3,
               project="/tmp/checkout-research-20261229-025839-people",
               project_name="checkout-research-20261229-025839-people")
    titles = ["Compare payment providers", "Find drop-off reasons", "Collect examples"]
    for i, (agent, title) in enumerate(zip(job["agents"], titles, strict=True)):
        agent.update(title=title, run_id=31 + i)
    # Another session does a job of the same name in the same folder.
    other = dict(job, id=41, planned=1, agents=[dict(job["agents"][0], id=9, run_id=41, title="Check the prices")])
    alone = pictures["swarm"](view, 1, "running")
    alone.update(id=51, name="Find the slow query", solo=True, grouped=False, folders=1)
    alone["agents"][0]["id"] = 12
    team = dict(pictures["swarm"](view, 2, "running"), solo=False, grouped=False, folders=1)
    live = dict(now=now, groups=[job, other], card=card)
    page = live_page(context, live)
    page.locator(".dock-handle").click()
    page.locator(".pin").click()
    works = page.locator(".work")
    heading = page.locator(".project-bar strong")
    expect(works).to_have_count(2)
    expect(page.locator(".project-title")).to_have_text(["Checkout research"] * 2)
    expect(page.locator(".project-folder").first).to_have_text(job["project_name"] + " and 2 more")
    expect(works.first.locator(".task")).to_have_text(titles)
    expect(works.last.locator(".task")).to_have_text(["Check the prices"])
    expect(heading).to_have_text("4 agents")
    expect(page.locator(".project-total")).to_have_count(0)
    screenshot(page, output / "groups.png")

    # Without a chosen agent the popup lists all of them.
    first = works.first
    first.get_by_role("button", name="View all").click()
    assert latest(page, "live_open") == dict(kind="swarm", id=None)
    first.locator(".agent").nth(1).click()
    first.get_by_role("button", name="View run").click()
    assert latest(page, "live_open") == dict(kind="swarm", id=32)

    # The next agent brings its own target, also straight after another one.
    first.locator(".agent").nth(2).click()
    first.get_by_role("button", name="View run").click()
    assert latest(page, "live_open") == dict(kind="swarm", id=33)

    # A hidden job stays hidden when the order changes, and the other one stays.
    works.last.get_by_role("button", name="Close Checkout research").click()
    expect(works).to_have_count(1)
    live["groups"] = [other, job]
    send(page, live)
    expect(works).to_have_count(1)
    expect(works.locator(".task")).to_have_text(titles)

    live["groups"] = [job, alone, team]
    send(page, live)
    expect(heading).to_have_text("1 swarm, 4 agents")
    assert page.locator(".sheet").evaluate("node => node.scrollWidth <= node.clientWidth")
    live["groups"] = [alone]
    send(page, live)
    expect(heading).to_have_text("1 agent")
    expect(page.locator(".project-title")).to_have_text("Find the slow query")
    live["groups"] = [dict(alone, planned=0, agents=[])]
    send(page, live)
    expect(heading).to_have_text("1 agent")
    live["groups"] = [dict(alone, name="")]
    send(page, live)
    expect(page.locator(".project-title")).to_have_text("shop-api")
    page.close()

    # The bubble card opens the run of the agent that was clicked.
    live = dict(now=now, groups=[job], card=dict(card, card_style="bubble"))
    page = pictures["page_for"](context, "live.html", {"live_snapshot": live, "live_pointed": True})
    page.evaluate("""() => { const host = __TAURI__.core, send = host.invoke; window.calls = [];
      host.invoke = (name, args) => { calls.push({name, args}); return send(name, args); }; }""")
    page.locator(".pill").click()
    expect(page.locator(".task-name")).to_have_text("Checkout research")
    page.locator(".agent").nth(2).click()
    assert latest(page, "live_open") == dict(kind="swarm", id=33)
    job.update(state="done", finished_at=now)
    for agent in job["agents"]:
        agent.update(state="done", confirmed=True, finished_at=now)
    page.evaluate("data => accept(data)", live)
    page.locator(".foot").get_by_role("button", name="View all").click()
    assert latest(page, "live_open") == dict(kind="swarm", id=None)

    # The card lets go of a finished job and shows it again when its next agent starts.
    page.evaluate("() => { for (const entry of entries.values()) entry.closed = true; refresh(); }")
    expect(page.locator(".pill, .sheet")).to_have_count(0)
    job.update(state="running", finished_at=None, planned=4)
    job["agents"].append(dict(job["agents"][0], id=77, run_id=77, state="running", finished_at=None, title="Sum up"))
    page.evaluate("data => accept(data)", live)
    expect(page.locator(".task-name")).to_have_text("Checkout research")

    # The next agent fails before the card saw it at work: that must not go unseen.
    def end(state):
        job.update(state=state, finished_at=now)
        for agent in job["agents"]:
            if agent["state"] == "running":
                agent.update(state=state, confirmed=state == "done", finished_at=now)
        page.evaluate("data => accept(data)", live)

    close = "() => { for (const entry of entries.values()) entry.closed = true; refresh(); }"
    end("done")
    page.evaluate(close)
    expect(page.locator(".pill, .sheet")).to_have_count(0)
    page.evaluate("data => accept(data)", live)
    expect(page.locator(".pill, .sheet")).to_have_count(0)
    job["agents"].append(dict(job["agents"][0], id=78, run_id=78, state="running", finished_at=None, title="Check it"))
    end("failed")
    expect(page.locator(".sheet")).to_contain_text("1 failed")
    page.evaluate(close)
    page.evaluate("data => accept(data)", live)
    expect(page.locator(".pill, .sheet")).to_have_count(0)
    job["agents"].append(dict(job["agents"][0], id=79, run_id=79, state="running", finished_at=None, title="Go on"))
    job.update(state="running", finished_at=None)

    # Another session's job in the same folder is a section of its own.
    live["groups"] = [job, other]
    page.evaluate("data => accept(data)", live)
    expect(page.locator(".sheet section .task-name")).to_have_text(["Checkout research"] * 2)
    page.close()


def check_tokens(context, view, card, output):
    """The number grows in the open card and takes no room from the state."""
    swarm = dict(pictures["swarm"](view, 3, "running"), tokens=dict(known="at_end"))
    live = dict(now=pictures["NOW"], groups=[swarm], card=card)
    dock = live_page(context, live)
    dock.locator(".dock-handle").click()
    dock.locator(".pin").click()
    bubble_card = dict(card, card_style="bubble")
    bubble = pictures["page_for"](context, "live.html", {
        "live_snapshot": dict(live, card=bubble_card), "live_pointed": True})
    bubble.locator(".pill").click()
    for page, style, row in ((dock, card, ".group-toggle"), (bubble, bubble_card, ".goal")):
        tokens = page.locator(".tokens")
        expect(tokens).to_have_text("Counted at end")
        page.locator(row).focus()
        for used, text in (
            (dict(known="at_least", tokens=140_000), "At least 140K tokens"),
            (dict(known="at_least", tokens=1_236_000), "At least 1.24M tokens"),
            (dict(known="exactly", tokens=1_300_000), "1.3M tokens"),
        ):
            swarm["tokens"] = used
            send(page, dict(live, card=style))
            expect(tokens).to_have_text(text)
            expect(page.locator(row)).to_be_focused()
        swarm["tokens"] = None
        send(page, dict(live, card=style))
        expect(tokens).to_be_hidden()
        swarm["tokens"] = dict(known="at_end")
        send(page, dict(live, card=style))
        expect(tokens).to_be_visible()
    bubble.close()

    # The longest names, folded, with a state and a progress at the right.
    swarm.update(name="Review the calendar, the post editor and keyboard navigation", planned=12,
                 project_name="a-very-long-project-folder-name-for-the-shop",
                 tokens=dict(known="at_least", tokens=999_000_000))
    swarm["agents"][0].update(state="done", confirmed=True, finished_at=live["now"])
    send(dock, live)
    dock.locator(".group-toggle").click()
    expect(dock.locator(".project-progress")).to_have_text("1 of 12 done")
    assert dock.locator(".group-toggle").evaluate("""row => {
        const box = name => row.querySelector(name).getBoundingClientRect();
        const [phase, progress, tokens, title] = ['.project-phase', '.project-progress', '.tokens', '.project-title'].map(box);
        const edge = row.getBoundingClientRect().right;
        return phase.right <= edge && progress.right <= edge && title.right <= phase.left
            && tokens.right <= progress.left && row.scrollWidth <= row.clientWidth;
    }""")
    screenshot(dock, output / "tokens.png")
    dock.close()


def check_token_press(context, view, card):
    """A press lasts while a number comes, changes and goes, and the card makes room for it."""
    swarm = pictures["swarm"](view, 3, "running")
    plain = dict(pictures["swarm"](view, 1, "running"), id=40, kind="run", name="")
    plain["agents"][0]["id"] = 41
    numbers = [None, dict(known="at_end"), dict(known="at_least", tokens=140_000),
               dict(known="exactly", tokens=1_300_000), None, dict(known="at_least", tokens=2_000)]

    def press(page, live, target, item):
        """Holds the button down on `target` through all the numbers of `item`."""
        item["tokens"] = numbers[-1]
        send(page, live)
        expect(target).to_be_visible()
        box = target.bounding_box()
        page.mouse.move(box["x"] + 6, box["y"] + box["height"] / 2)
        page.mouse.down()
        for minutes, tokens in enumerate(numbers):
            item["tokens"] = tokens
            # The time goes on too.
            send(page, dict(live, now=pictures["timestamp"](minutes / 2)))
            shown = page.locator(".tokens").filter(has_text=re.compile("."))
            expect(shown).to_have_count(1 if tokens else 0)
            page.wait_for_timeout(30)
        page.mouse.up()

    dock = live_page(context, dict(now=pictures["NOW"], groups=[swarm], card=card))
    dock.locator(".dock-handle").click()
    dock.locator(".pin").click()
    toggle = dock.locator(".group-toggle")
    live = dict(now=pictures["NOW"], groups=[swarm], card=card)
    for part in (".project-title", ".project-folder", ".tokens"):
        before = toggle.get_attribute("aria-expanded")
        press(dock, live, dock.locator(part), swarm)
        expect(toggle).to_have_attribute("aria-expanded", "false" if before == "true" else "true")

    docked, card = card, dict(card, card_style="bubble")
    bubble = pictures["page_for"](context, "live.html", {
        "live_snapshot": dict(live, card=card), "live_pointed": True})
    bubble.evaluate("""() => { const host = __TAURI__.core, send = host.invoke; window.calls = [];
      host.invoke = (name, args) => { calls.push({name, args}); return send(name, args); }; }""")
    bubble.locator(".pill").click()

    def opens(live, target, item):
        bubble.evaluate("calls.length = 0")
        press(bubble, live, target, item)
        assert latest(bubble, "live_open") == dict(kind=item["kind"], id=item["id"])

    live = dict(live, card=card)
    for part in (".task-name", ".goal .tokens", ".agent .task"):
        opens(live, bubble.locator(part).first, swarm)
    # Two in one project: each has its number beside its name, also one without a name.
    live = dict(live, groups=[swarm, plain])
    swarm["tokens"] = None
    send(bubble, live)
    expect(bubble.locator(".name-text")).to_have_text(["Audit the login", "Run"])
    for part in (".name-text", ".name .tokens"):
        opens(live, bubble.locator(".work").last.locator(part), plain)
    plain["tokens"] = dict(known="at_least", tokens=5_000)
    send(bubble, live)
    expect(bubble.locator(".work").last.locator(".name")).to_contain_text("At least 5K tokens")

    # A number that needs another line: the window was as large as the card before.
    agents = swarm["agents"]
    swarm["agents"] = [dict(agents[i % 3], id=100 + i, state=state) for i, state in
                       enumerate(["running"] * 24 + ["done"] * 24 + ["failed"] * 24)]
    swarm["project_name"] = "a-very-long-project-folder-name-for-the-shop"
    swarm["tokens"] = None
    for page, style, line in ((bubble, card, ".summary"), (dock, docked, ".project-place")):
        if page is dock:
            swarm["agents"] = agents
        live = dict(live, groups=[swarm], card=style)
        send(page, live)
        page.wait_for_timeout(600)
        page.locator(".group-toggle, .goal").focus()
        before = latest(page, "live_resize")
        page.set_viewport_size(before)
        height = page.locator(line).bounding_box()["height"]
        send(page, dict(live, groups=[dict(swarm, tokens=dict(known="at_least", tokens=999_000_000))]))
        expect(page.locator(".tokens")).to_be_visible()
        page.wait_for_timeout(100)
        after = latest(page, "live_resize")
        grown = page.locator(line).bounding_box()["height"] - height
        assert grown > 10 and after["height"] >= before["height"] + grown - 1, (before, after, grown)
        page.set_viewport_size(after)
        assert page.locator(".sheet").evaluate("node => node.scrollHeight <= node.clientHeight")
        page.close()


def check_card_actions(context, view, card, output):
    group = pictures["swarm"](view, 2, "running")
    live = dict(now=pictures["NOW"], groups=[group], card=card)
    page = live_page(context, live)
    handle = page.locator(".dock-handle")
    expect(handle.locator(".indicator i")).to_have_count(5)
    expect(handle.locator(".dock-mark path")).to_have_count(3)
    handle.hover()
    page.mouse.down()
    bounds = handle.bounding_box()
    page.mouse.move(bounds["x"] + 28, bounds["y"] + 35)
    page.mouse.up()
    assert page.evaluate("calls.some(call => call.name === 'live_drag')")
    expect(handle).to_have_attribute("aria-expanded", "false")
    # Emulate only the viewport constraints, without a real macOS window.
    page.set_viewport_size(dict(width=48, height=78))
    handle.click()
    requested = latest(page, "live_resize")
    assert requested["width"] == 464 and requested["height"] > 200
    page.set_viewport_size(requested)
    expect(page.locator(".sheet")).to_be_in_viewport(ratio=1)
    assert page.locator(".sheet").evaluate("node => node.scrollWidth <= node.clientWidth")
    group.update(state="paused")
    send(page, live)
    expect(page.locator(".project-phase")).to_contain_text("Paused")
    group.update(state="running")
    send(page, live)
    modes = dict(active=dict(mode="burn", until=pictures["timestamp"](60)), now=live["now"], all=[])
    page.evaluate("modes => acceptModes({modes, notices:[]})", modes)
    expect(handle.locator(".flame")).to_be_visible()
    page.evaluate("acceptSetup({fresh:true, clis:[]})")
    page.set_viewport_size(latest(page, "live_resize"))
    expect(page.locator(".notice")).to_have_count(2)
    expect(page.get_by_text("Connect your coding apps")).to_be_visible()
    expect(page.get_by_text("Add 1 hour")).to_be_visible()
    send(page, live)
    expect(page.locator(".notice")).to_have_count(2)
    page.locator(".notice .close").click()
    expect(page.locator(".notice")).to_have_count(1)
    page.evaluate("acceptOffer({kind:'model', id:'news', name:'New model', company:'Company', why:'Now available.', changes:[]})")
    expect(page.locator("[data-offer]")).to_be_visible()
    page.locator("[data-offer] .close").click()
    expect(page.locator("[data-offer]")).to_have_count(0)
    page.evaluate("acceptModes({modes:null, notices:[]})")
    group.update(state="stopped", finished_at=live["now"])
    for agent in group["agents"]:
        agent.update(state="done", finished_at=live["now"], confirmed=False)
    send(page, live)
    page.set_viewport_size(latest(page, "live_resize"))
    expect(page.locator(".project-phase")).to_contain_text("Stopped")
    page.locator(".group-toggle").click()
    expect(page.get_by_role("button", name="View run")).to_be_visible()
    screenshot(page, output / "stopped.png")
    page.keyboard.press("Escape")
    expect(handle).to_have_attribute("aria-expanded", "false")
    expect(page.locator(".dock-bubble")).to_have_count(0)
    page.close()


if __name__ == "__main__":
    output = Path(tempfile.mkdtemp(prefix="swarmyard-dock-"))
    print(f"Dock screenshots in {output}", flush=True)
    errors = []

    def watch(page):
        page.on("pageerror", lambda error: errors.append(str(error)))
        page.on("console", lambda message: errors.append(message.text) if message.type == "error" else None)

    config = pictures["settings"]()
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(channel="chrome", args=["--allow-file-access-from-files"])
        context = browser.new_context(reduced_motion="reduce")
        context.on("page", watch)
        preferences = check_picker(context, pictures["popup"](config))
        check_dock(context, config, preferences)
        check_capacity(context, config, preferences)
        check_threshold(context, config, preferences, output)
        check_groups(context, config, preferences, output)
        check_tokens(context, config, preferences, output)
        check_token_press(context, config, preferences)
        check_seeding(context, config, preferences)
        check_feed(context, config, preferences)
        check_card_actions(context, config, preferences, output)
        context.close()
        for theme in ("light", "dark"):
            for side in ("left", "right"):
                folder = output / f"{theme}-{side}"
                card = dict(preferences, card_style="dock_" + side)
                reduced = side == "left"
                context = browser.new_context(color_scheme=theme, reduced_motion="reduce")
                context.on("page", watch)
                check_activity(context, config, card, folder)
                context.close()
                context = browser.new_context(color_scheme=theme, reduced_motion="reduce" if reduced else "no-preference")
                context.on("page", watch)
                check_list(context, config, card, folder, reduced)
                context.close()
                # Each side with and without reduced motion.
                still = reduced == (theme == "light")
                context = browser.new_context(color_scheme=theme, reduced_motion="reduce" if still else "no-preference")
                context.on("page", watch)
                check_native_hover(context, config, card, still)
                context.close()
        browser.close()
    assert not errors, errors
