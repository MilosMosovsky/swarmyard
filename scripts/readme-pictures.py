#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright", "Pillow"]
# ///
"""Render every README picture from desktop/dist with synthetic account data.

Run scripts/readme-pictures.py [output directory] on macOS with Chrome.
The hero illustrates an example conversation next to the real Usage view.
Rust supplies the default routing table and provider list. No installed agent is queried.
"""
import base64
import io
import json
import os
import subprocess
import sys
import tempfile
import tomllib
from datetime import datetime, timedelta
from functools import cache
from pathlib import Path

from PIL import Image
from playwright.sync_api import sync_playwright

ROOT = Path(__file__).resolve().parent.parent
SITE = ROOT / "desktop/dist"
PICTURES = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / "assets/readme"
NOW = "2026-12-26T16:55:00Z"


def timestamp(minutes):
    return (datetime.fromisoformat(NOW) + timedelta(minutes=minutes)).isoformat()


@cache
def desktop_data():
    with tempfile.TemporaryDirectory() as tmp:
        file = Path(tmp) / "view.json"
        subprocess.run(
            ["cargo", "test", "-q", "--locked", "-p", "swarmyard-desktop", "--", "--ignored", "write_the_view"],
            cwd=ROOT, env={**os.environ, "SWARMYARD_VIEW": str(file)}, check=True, stdout=subprocess.DEVNULL)
        return file.read_text(), Path(f"{file}.js").read_text()


def settings():
    view, _ = desktop_data()
    return json.loads(view)


def swarm(view, count, state):
    names = {m["id"]: m["name"] for m in view["models"]}
    rows = [
        ("Check the login form", "claude", "opus"),
        ("Review session expiry", "codex", "astra"),
        ("Test password resets", "antigravity", "helium"),
        ("Check the findings", "claude", "sonnet"),
        ("Verify the fixes", "codex", "sol"),
        ("Write the report", "claude", "opus"),
    ][:count]
    ended = NOW if state == "done" else None
    levels = {(entry["model"], entry["effort"]): tier["level"]
              for tier in view["levels"] for entry in tier["entries"]}
    agents = [
        dict(id=i, title=t, provider=p, model=names[m], effort="high",
             level=levels.get((m, "high")) or levels.get((m, "auto")), state=state,
             started_at=timestamp(-6 + i), finished_at=ended)
        for i, (t, p, m) in enumerate(rows)
    ]
    return dict(id=18, kind="swarm", project="/code/shop-api", project_name="shop-api", name="Audit the login",
                state=state, started_at=timestamp(-6), finished_at=ended, planned=count, checking=None, agents=agents)


def popup(view):
    providers, verdicts, forecasts = [], [], []
    colors = {
        "claude": dict(light=[135, 82, 205], dark=[189, 154, 250]),
        "antigravity": dict(light=[60, 110, 157], dark=[140, 185, 217]),
        "codex": dict(light=[196, 121, 16], dark=[247, 190, 106]),
    }
    for provider, used, projected, hours, trend in [
        ("claude", 28, 67, 75, "to_spare"),
        ("antigravity", 23, 83, 102, "on_track"),
        ("codex", 57, 134, 88, "too_fast"),
    ]:
        quota = "gemini" if provider == "antigravity" else "weekly"
        line = 100 * (1 - hours / 168)
        account = dict(account="", used_pct=used, line_pct=line, ahead=used-line, resets_at=timestamp(60*hours))
        limits = dict(quota=quota, target_pct=100, pending_pct=0, depleted=False, accounts=[account])
        providers.append(dict(provider=provider, state="fresh", reading_taken_at=NOW, quotas=[limits]))
        key = dict(provider=provider, quota=quota, account="")
        verdicts.append(dict(**key, color=colors[provider], heat="warm" if projected > 100 else "fine", trend=trend, off=used-line))
        rate = (projected-used)*24/hours
        forecasts.append(dict(**key, basis="last_24h", projected_pct_at_reset=projected, pct_per_day=rate,
                              hits_limit_at=timestamp(round(1440*(100-used)/rate)) if projected > 100 else None,
                              recent=[rate*f/100 for f in [8, 3, 0, 0, 0, 2, 8, 14, 17, 15, 23, 10]]))
    providers[-1]["credits"] = [dict(id="reset", status="available", expires_at=timestamp(460))]
    run = swarm(view, 3, "running")
    ids = {(m["provider"], m["name"]): m["id"] for m in view["models"]}
    tasks = [dict(step=a["title"], round=1, state=state, provider=a["provider"],
                  model=ids[a["provider"], a["model"]])
             for a, state in zip(run["agents"], ["done", "running", "waiting"])]
    current = dict(id=18, project=run["project"], goal=run["name"], started_at=run["started_at"],
                   state="running", done=1, total=3, tasks=tasks, change=5, opened=True)
    previous = dict(current, id=17, state="done", done=3, goal="Update the shopping cart", opened=False,
                    tasks=[dict(t, state="done") for t in tasks], started_at=timestamp(-28),
                    finished_at=timestamp(-10), result_path="/code/shop-api/result.md")
    clis = [dict(cli=cli, state="ready", changes=[], notes=[]) for cli in ("claude", "codex", "agy")]
    profiles = json.loads((ROOT / "config/profiles.json").read_text())
    return dict(
        config=view, version=tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"],
        status=dict(now=NOW, providers=providers), autostart=True, verdicts=verdicts, forecasts=forecasts,
        together=dict(room=True, gap=None, next_reset=timestamp(4500), provisional=False,
                      providers=["Claude", "Antigravity", "Codex"]),
        modes=dict(all=profiles + [dict(id="burn", name="Burn")], home="power"),
        usage=dict(enabled=True, calls=48, tools=[], picks=[], days=7),
        swarm=dict(swarms=[current, previous], clis=clis, weekly_share=10,
                   keywords=dict(built_in=[dict(word="swarm", strength="strong", on=True)], added=[])))


def page_for(context, file, answers):
    page = context.new_page()
    page.set_default_timeout(18000)
    _, provider_script = desktop_data()
    page.add_init_script(provider_script)
    page.add_init_script("""{
      const data = %s;
      window.__TAURI__ = {core:{invoke:async name=>data[name]??null},event:{
        listen:async (name, callback) => {
          const handler = event => callback({payload:event.detail});
          window.addEventListener(name, handler);
          return () => window.removeEventListener(name, handler);
        }
      }};
    }""" % json.dumps(answers))
    page.goto((SITE / file).as_uri())
    return page


def capture(context, view):
    images = {}
    overview = popup(view)
    # Show both reset cadences in one Usage capture.
    short = overview["status"]["providers"][0]["quotas"][0]
    short["quota"] = "five_hour"
    short["accounts"][0].update(resets_at=timestamp(172), line_pct=100 * 128 / 300)
    for readings in (overview["forecasts"], overview["verdicts"]):
        readings[0]["quota"] = short["quota"]
    page = page_for(context, "index.html", {"snapshot": overview, "live_output": {
        "codex": 146000, "claude": 54000, "minutes": [3300] * 59 + [5300], "per_hour": 318000,
        "targets": {"codex": 180000, "claude": 220000},
    }})
    page.get_by_text("318,000", exact=True).wait_for()

    def shoot(key):
        page.mouse.move(900, 0)
        page.evaluate("document.activeElement?.blur()")
        panel = page.locator("#panel")
        assert panel.evaluate("e => e.scrollWidth <= e.clientWidth && e.querySelector('main').scrollHeight <= e.querySelector('main').clientHeight + 1")
        images[key] = panel.screenshot(omit_background=True)

    page.get_by_text("Claude", exact=True).first.wait_for()
    page.locator(".bank-toggle").wait_for()
    assert page.locator(".window-rail").count() == 3
    shoot("pace")
    page.locator("#config").click()
    page.locator('[data-key="models"]').wait_for()
    page.locator("#pace[data-banked]").wait_for()
    shoot("levels")
    page.locator("#swarm").click()
    page.locator('[data-key="swarm-18"]').wait_for()
    shoot("swarm")
    page.locator('[data-key="swarm-18"]').click()
    shoot("run")
    page.close()
    prefs = dict(live_card=True, card_style="dock_right", dock_hover=True)
    sample = popup({**view, **prefs})
    sample["modes"].update(auto=True, warn=True)
    page = page_for(context, "index.html", {"snapshot": sample})
    page.locator("#config").click()
    page.locator('[data-key="settings"]').click()
    page.locator('[data-key="card-right"][aria-pressed="true"]').wait_for()
    shoot("settings")
    page.close()

    activity = swarm(view, 3, "running")
    activity["agents"][0].update(state="done", finished_at=timestamp(-1))
    data = dict(now=NOW, groups=[activity])
    page = page_for(context, "live.html", {"live_snapshot": data})
    page.locator(".pill").wait_for()
    panel = ".frame:not(.leaving) .panel"
    images["pill"] = page.locator(panel).screenshot(omit_background=True)
    page.close()
    activity.update(planned=4, queued=1)
    page = page_for(context, "live.html", {"live_snapshot": dict(data, card=prefs, at_once=2),
                                           "live_pointed": True})
    page.locator(".dock-handle").wait_for()
    assert page.locator(".dock-handle .working").inner_text() == "2"
    page.locator(".dock-handle .queue-clock").wait_for()
    images["handle"] = page.locator(".dock-frame").screenshot(omit_background=True)
    page.locator(".dock-handle").hover()
    page.locator(".sheet").wait_for()
    page.locator(".agent .effort").first.wait_for()
    page.locator(".queue-total").wait_for()
    images["open"] = page.locator(".dock-frame").screenshot(omit_background=True, animations="disabled")
    page.close()
    # Match the run detail: one working, one done and one waiting for a dependency.
    activity.update(planned=3, queued=0)
    activity["agents"][-1].update(state="waiting", started_at=None)
    page = page_for(context, "live.html", {"live_snapshot": dict(data, card=prefs, at_once=2)})
    assert page.locator(".dock-handle .working").inner_text() == "1"
    images["run_handle"] = page.locator(".dock-frame").screenshot(omit_background=True)
    page.close()
    return images


def example(view, bubble):
    names = {m["id"]: m["name"] for m in view["models"]}
    lines = [
        ("codex", "astra", "Build", "The export is ready. Could you check how the names look in a spreadsheet?"),
        ("claude", "opus", "Review", "Names with commas might split across two columns. Can you try one?"),
        ("antigravity", "neon", "Independent check", "Confirmed. I exported “Lee, Sam” and got two cells. The field needs quotes."),
        ("codex", "astra", "Fix", "Fixed. “Lee, Sam” stays in one cell. I added a test. All tests pass."),
    ]
    messages = "".join(
        f'<article><i style="mask-image:url({(SITE / (provider + ".svg")).as_uri()})"></i>'
        f'<div><b>{names[model]}</b><span>{role}</span><p>{message}</p></div></article>'
        for provider, model, role, message in lines)
    return f"""<aside>
      <header>Example swarm{bubble}</header>
      <blockquote>Add a CSV export to Orders. Have two other models review it and fix any bugs.</blockquote>
      <small>Swarmyard picked these models automatically</small>
      {messages}
    </aside>"""


def features():
    # Standalone captions travel with the illustration when it is shared.
    items = [
        ("M3 12h4c5 0 5-7 10-7h4m-3-3 3 3-3 3M7 12c5 0 5 7 10 7h4m-3-3 3 3-3 3",
         "Automatic routing", "Swarmyard picks a model for each step based on the task and your limits."),
        ("M18 10a8 8 0 1 1-16 0 8 8 0 1 1 16 0Zm-2 6 6 6M6.5 10l2.5 2.5 4.5-5",
         "Independent judges", "Another agent checks each finding, using a different provider when possible."),
        ("M4 3h12a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H9l-5 4v-4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2ZM6 8h8M6 11h4m12-3v9a2 2 0 0 1-2 2v3l-5-3h-4",
         "Advisor", "Ask a model from another company for a second opinion before you decide."),
        ("M3 10a9 9 0 1 1 1 7M3 4v6h6m3-3v5l3 2",
         "Free reset alerts", "See when each plan resets and get a heads-up before a free Codex reset expires."),
    ]
    blocks = "".join(
        f'<div><svg viewBox="0 0 24 24"><path d="{path}"/></svg><b>{title}</b><p>{text}</p></div>'
        for path, title, text in items)
    return f"<footer>{blocks}</footer>"


def write(context, theme, shots, name, keys, view):
    # Lay out fresh, full-size captures. Each panel keeps its own natural height.
    images = []
    for key in keys:
        src = base64.b64encode(shots[key]).decode("ascii")
        width = Image.open(io.BytesIO(shots[key])).width // 2
        images.append(f'<img class="{key}" width="{width}" src="data:image/png;base64,{src}">')
    if name == "hero":
        images[0] = example(view, images[0])
    sky = (SITE / f"flight-{theme}.svg").as_uri()
    mark = (SITE / "mark.svg").as_uri()
    light = theme == "light"
    page = context.new_page()
    css = (SITE / "shared.css").as_uri()
    scene = f"""<!doctype html><meta charset="utf-8"><link rel="stylesheet" href="{css}"><style>
      * {{ box-sizing: border-box }}
      body {{ margin: 0 }}
      main {{ display: inline-flex; flex-direction: column; border-radius: 24px; padding: 38px;
              background: {'#f0e8fa' if light else '#30253f'}; gap: 32px; overflow: hidden }}
      section {{ display: flex; align-items: flex-start; gap: 30px }}
      .card section {{ display: grid; grid-template-columns: auto auto auto; justify-items: center;
                       align-items: center; grid-template-rows: 1fr auto auto 1fr; gap: 38px 28px }}
      .settings {{ grid-area: 1 / 1 / 5 / 2 }}
      .pill {{ grid-area: 2 / 2; justify-self: end }}
      .handle {{ grid-area: 2 / 3; justify-self: start }}
      .open {{ grid-area: 3 / 2 / 4 / 4 }}
      img, aside {{ display: block; filter: drop-shadow(0 10px 14px #20112f30) drop-shadow(0 2px 3px #20112f18) }}
      .hero {{ background-image: url('{sky}'); background-position: center; background-size: cover; padding: 32px 38px 0; gap: 30px }}
      .hero section {{ align-items: stretch }}
      .hero .pill {{ margin-left: auto }}
      .hero .handle {{ align-self: center; margin-left: -19px; margin-right: -21px }}
      .swarm .run_handle {{ align-self: center; margin-left: -20px }}
      aside {{ width: 438px; padding: 24px 26px; display: flex; flex-direction: column;
               justify-content: space-between; gap: 12px; border-radius: 22px;
               background: var(--surface); border: 1px solid var(--edge); font-size: 16px; letter-spacing: -.22px }}
      header {{ display: flex; align-items: center; gap: 10px; font-size: 23px; letter-spacing: -.7px; font-weight: 650 }}
      i {{ display: block; width: 24px; height: 24px; background: var(--accent);
           mask: url('{mark}') center / contain no-repeat }}
      blockquote {{ margin: 0 0 0 24px; border-radius: 16px 16px 4px 16px; padding: 13px 16px;
                    font-weight: 500; background: var(--tint) }}
      small {{ font-size: 14px; text-align: center; color: var(--accent); font-weight: 550 }}
      article {{ display: grid; grid-template-columns: 24px 1fr; gap: 12px }}
      article i {{ background: var(--ink) }}
      span {{ color: var(--secondary); font-size: 14px; margin-left: 9px }}
      p {{ margin-top: 3px; color: var(--usage-text); text-wrap: pretty }}
      footer {{ display: grid; grid-template-columns: repeat(4, 1fr); gap: 23px; contain: inline-size;
                background: var(--surface); margin-inline: -38px; padding: 25px 38px 30px;
                font-size: 15px; letter-spacing: -.15px; line-height: 1.38 }}
      footer svg {{ width: 25px; height: 25px; fill: none; stroke: var(--accent); stroke-width: 1.8;
                    stroke-linecap: round; stroke-linejoin: round; display: block; margin-bottom: 10px }}
      footer b {{ font-size: 17px; letter-spacing: -.35px }}
      footer p {{ margin-top: 5px }}
    </style><main class="{name}">
      <section>{''.join(images)}</section>
      {features() if name == 'hero' else ''}
    </main>"""
    with tempfile.TemporaryDirectory() as tmp:
        layout = Path(tmp) / "picture.html"
        layout.write_text(scene)
        page.goto(layout.as_uri())
        assert page.evaluate("Array.from(document.images).every(i => i.naturalWidth > 0)")
        if name == "hero":
            assert page.locator(".handle").evaluate("i => i.getBoundingClientRect().right >= i.closest('main').getBoundingClientRect().right - 40")
            assert page.locator(".pace").evaluate("i => Math.abs(i.height - i.naturalHeight / 2) <= 1")
        raw = page.locator("main").screenshot(omit_background=True)
    image = Image.open(io.BytesIO(raw))
    image.save(PICTURES / f"{name}-{theme}.webp", quality=94, method=6)
    page.close()


def main():
    view = settings()
    PICTURES.mkdir(exist_ok=True, parents=True)
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(channel="chrome", args=["--allow-file-access-from-files"])
        for theme in ("light", "dark"):
            context = browser.new_context(color_scheme=theme, timezone_id="Europe/Bratislava",
                                          viewport={"width": 1500, "height": 1250},
                                          device_scale_factor=2, reduced_motion="reduce")
            shots = capture(context, view)
            for name, keys in {"hero": ["pill", "pace", "handle"], "swarm": ["swarm", "run", "run_handle"],
                               "levels": ["levels"], "pace": ["pace"], "card": ["settings", "pill", "handle", "open"]}.items():
                write(context, theme, shots, name, keys, view)
            context.close()
        browser.close()


if __name__ == "__main__":
    main()
