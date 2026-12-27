#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright", "Pillow"]
# ///
"""Render every README picture from desktop/dist with synthetic account data.

Run scripts/readme-pictures.py [output directory] on macOS with Chrome.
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
    agents = [
        dict(id=i, title=t, provider=p, model=names[m], effort="high", level="frontier", state=state,
             started_at=timestamp(-6 + i), finished_at=ended)
        for i, (t, p, m) in enumerate(rows)
    ]
    return dict(id=18, kind="swarm", project="/code/shop-api", project_name="shop-api", name="Audit the login",
                state=state, started_at=timestamp(-6), finished_at=ended, planned=count, checking=None, agents=agents)


def popup(view):
    providers, verdicts, forecasts = [], [], []
    colors = {
        "claude": dict(light=[36, 106, 177], dark=[127, 194, 231]),
        "antigravity": dict(light=[24, 115, 158], dark=[118, 199, 218]),
        "codex": dict(light=[196, 121, 16], dark=[247, 190, 106]),
    }
    for provider, used, projected, hours, trend in [
        ("claude", 36, 67, 75, "to_spare"),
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
    tasks = [dict(step=a["title"], round=1, state=state, provider=a["provider"], model=a["model"])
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
      window.__TAURI__ = {core:{invoke:async name=>data[name]??null},event:{listen:async()=>()=>{}}};
    }""" % json.dumps(answers))
    page.goto((SITE / file).as_uri())
    return page


def capture(context, view):
    images = {}
    page = page_for(context, "index.html", {"snapshot": popup(view), "live_output": {
        "codex": 146000, "claude": 54000, "minutes": [3300] * 59 + [5300], "per_hour": 318000,
        "targets": {"codex": 180000, "claude": 220000},
    }})
    page.locator(".output-toggle.flowing").wait_for()

    def shoot(key):
        page.mouse.move(900, 0)
        page.evaluate("document.activeElement?.blur()")
        panel = page.locator("#panel")
        assert panel.evaluate("e => e.scrollWidth <= e.clientWidth && e.querySelector('main').scrollHeight <= e.querySelector('main').clientHeight + 1")
        images[key] = panel.screenshot(omit_background=True)

    page.get_by_text("Claude", exact=True).first.wait_for()
    shoot("pace")
    page.locator("#config").click()
    page.locator('[data-key="models"]').wait_for()
    shoot("levels")
    page.locator("#swarm").click()
    page.locator('[data-key="swarm-18"]').wait_for()
    shoot("swarm")
    page.locator('[data-key="swarm-18"]').click()
    shoot("run")
    page.close()
    prefs = dict(live_card=True, card_style="dock_right", dock_hover=False)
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
    page = page_for(context, "live.html", {"live_snapshot": dict(data, card=prefs)})
    page.locator(".dock-handle").wait_for()
    images["handle"] = page.locator(panel).screenshot(omit_background=True)
    page.locator(".dock-handle").click()
    page.mouse.move(900, 0)
    page.locator(".sheet").wait_for()
    images["open"] = page.locator(panel).screenshot(omit_background=True)
    page.close()
    return images


def write(context, theme, shots, name, keys):
    # Lay out fresh, full-size captures. Each panel keeps its own natural height.
    images = []
    for key in keys:
        src = base64.b64encode(shots[key]).decode("ascii")
        width = Image.open(io.BytesIO(shots[key])).width // 2
        images.append(f'<img class="{key}" width="{width}" src="data:image/png;base64,{src}">')
    sky = (SITE / f"flight-{theme}.svg").as_uri()
    mark = (SITE / "mark.svg").as_uri()
    light = theme == "light"
    page = context.new_page()
    scene = f"""<!doctype html><meta charset="utf-8"><style>
      * {{ box-sizing: border-box }}
      body {{ margin: 0 }}
      main {{ display: inline-flex; flex-direction: column; border-radius: 24px; padding: 38px;
              background: {'#e4edfc' if light else '#1b2840'}; gap: 32px; overflow: hidden }}
      section {{ display: flex; align-items: flex-start; gap: 30px }}
      .card section {{ display: grid; grid-template-columns: auto auto auto; justify-items: center;
                       align-items: center; grid-template-rows: 1fr auto auto 1fr; gap: 38px 28px }}
      .settings {{ grid-area: 1 / 1 / 5 / 2 }}
      .pill {{ grid-area: 2 / 2; justify-self: end }}
      .handle {{ grid-area: 2 / 3; justify-self: start }}
      .open {{ grid-area: 3 / 2 / 4 / 4 }}
      img {{ display: block; filter: drop-shadow(0 10px 14px #06183230) drop-shadow(0 2px 3px #06183218) }}
      .hero {{ background: url('{sky}') center right / cover; padding: 48px 56px 58px }}
      header {{ display: flex; align-items: center; justify-content: center; gap: 12px;
                font: 650 38px -apple-system, system-ui; letter-spacing: -1.6px;
                color: {'#162846' if light else '#fff'} }}
      i {{ width: 43px; height: 43px; background: {'#365cd5' if light else '#91baff'};
           mask: url('{mark}') center / contain no-repeat }}
    </style><main class="{name}">
      {'<header><i></i>Swarmyard</header>' if name == 'hero' else ''}
      <section>{''.join(images)}</section>
    </main>"""
    with tempfile.TemporaryDirectory() as tmp:
        layout = Path(tmp) / "picture.html"
        layout.write_text(scene)
        page.goto(layout.as_uri())
        assert page.evaluate("Array.from(document.images).every(i => i.naturalWidth > 0)")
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
            for name, keys in {"hero": ["pace", "swarm"], "swarm": ["swarm", "run"],
                               "levels": ["levels"], "pace": ["pace"], "card": ["settings", "pill", "handle", "open"]}.items():
                write(context, theme, shots, name, keys)
            context.close()
        browser.close()


if __name__ == "__main__":
    main()
