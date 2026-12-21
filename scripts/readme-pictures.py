#!/usr/bin/env python3
"""Puts the app's own pages, as they look now, into the pictures of the README.

Run it on a Mac with Chrome and Pillow after model names or the look of the live
card or the Config page changed: scripts/readme-pictures.py [folder for drafts]

It replaces the card in hero-*.webp and card-*.webp and the page in
levels-*.webp, at the place where the old one is. The rest of the pictures
stays. Everything shown is made up. Look at the results before you commit them.
"""
import json, os, re, shutil, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from PIL import Image, ImageChops, ImageStat

ROOT = Path(__file__).resolve().parent.parent
PICTURES = ROOT / "assets/readme"
CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
OUT = Path(sys.argv[1] if len(sys.argv) > 1 else tempfile.mkdtemp())
NOW = "2026-12-18T09:41:00Z"


def settings():
    file = OUT / "view.json"
    subprocess.run(
        ["cargo", "test", "-q", "--locked", "-p", "swarmyard-desktop", "--", "--ignored", "write_the_view"],
        cwd=ROOT, env={**os.environ, "SWARMYARD_VIEW": str(file)}, check=True, stdout=subprocess.DEVNULL)
    return json.loads(file.read_text())


def swarm(view, count, state):
    """The same made-up swarm in every picture, with the names of the default config."""
    names = {m["id"]: m["name"] for m in view["models"]}
    rows = [
        ("Find: missing checks", "claude", "opus", "medium", "frontier", 125),
        ("Find: token handling", "codex", "astra", "high", "frontier", 99),
        ("Find: race conditions", "antigravity", "helium", "xhigh", "frontier", 73),
        ("Check: session cookie never expires", "codex", "astra", "high", "frontier", 65),
        ("Check: refresh token is logged", "claude", "opus", "medium", "frontier", 40),
        ("Report", "claude", "sonnet", "medium", "standard", 20),
    ][:count]
    ago = lambda s: f"2026-12-18T09:{40 - s // 60:02}:{(60 - s % 60) % 60:02}Z" if s % 60 else f"2026-12-18T09:{41 - s // 60:02}:00Z"
    ended = NOW if state == "done" else None
    agents = [
        dict(id=i, title=t, provider=p, model=names[m], effort=e, level=l, state=state, started_at=ago(s), finished_at=ended)
        for i, (t, p, m, e, l, s) in enumerate(rows, 1)
    ]
    group = dict(id=18, kind="swarm", project="/code/shop-api", project_name="shop-api", name="Audit the login",
                 state=state, started_at=ago(125), finished_at=ended, planned=count, checking=None, agents=agents)
    return dict(now=NOW, groups=[group])


def shoot(name, page, answers, size, dark, then=""):
    """A picture of one page of the app, with these answers in place of the app's."""
    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        site = Path(tmp) / "dist"
        shutil.copytree(ROOT / "desktop/dist", site)
        mock = """<script>{const answers=%s;window.__TAURI__={core:{invoke:async c=>answers[c]??null},event:{listen:async()=>()=>{}}};
          addEventListener('DOMContentLoaded',()=>setTimeout(()=>{%s},400));}</script>""" % (json.dumps(answers), then)
        html = re.sub(r'<meta http-equiv="Content-Security-Policy"[^>]*>', "", (site / page).read_text())
        (site / page).write_text(html.replace("<head>", "<head>" + mock, 1))
        file = OUT / f"{name}-{'dark' if dark else 'light'}.png"
        subprocess.run(
            [CHROME, "--headless=new", "--disable-gpu", "--no-first-run", "--hide-scrollbars", "--force-prefers-reduced-motion",
             "--allow-file-access-from-files", f"--user-data-dir={tmp}/profile", "--virtual-time-budget=2500",
             "--window-size=%d,%d" % size, "--force-device-scale-factor=2", "--default-background-color=00000000",
             f"--blink-settings=preferredColorScheme={0 if dark else 1}", f"--screenshot={file}", (site / page).as_uri()],
            capture_output=True, timeout=50, check=True)
        image = Image.open(file).convert("RGBA")
    # Without the shadow around it: that is in the picture already.
    solid = image.getchannel("A").point(lambda a: 255 if a == 255 else 0)
    return image.crop(solid.getbbox())


def put(picture, new, near):
    """Lays `new` over the old one, which is within a few pixels of `near`."""
    def off(at):
        old = picture.crop((*at, at[0] + new.width, at[1] + new.height))
        return sum(ImageStat.Stat(ImageChops.difference(old, new.convert("RGB"))).mean)
    x, y = near
    at = min(((a, b) for a in range(x - 8, x + 9) for b in range(y - 8, y + 9)), key=off)
    print(f"  at {at}, size {new.size}, difference {off(at):.1f}")
    picture.paste(new, at, new.getchannel("A").point(lambda a: 255 if a == 255 else 0))


def replace(name, parts):
    for dark in (True, False):
        file = PICTURES / f"{name}-{'dark' if dark else 'light'}.webp"
        old = Image.open(file).convert("RGBA")
        picture = old.convert("RGB")
        print(file.name)
        for images, near in parts:
            put(picture, images[dark], near)
        picture.putalpha(old.getchannel("A"))
        picture.save(file, quality=90, method=6)


def main():
    view = settings()
    page = {"snapshot": dict(version="", autostart=True, status=None, forecasts=[], verdicts=[], usage=None, swarm=None, config=view)}
    config = "[...document.querySelectorAll('button')].find(b=>b.textContent.trim()==='Config').click();document.activeElement.blur()"
    jobs = {
        "one": ("live.html", {"live_snapshot": swarm(view, 1, "running")}, (560, 460)),
        "three": ("live.html", {"live_snapshot": swarm(view, 3, "running")}, (560, 460)),
        "done": ("live.html", {"live_snapshot": swarm(view, 6, "done")}, (560, 460)),
        "levels": ("index.html", page, (360, 820), config),
    }
    with ThreadPoolExecutor(4) as pool:
        wait = {(n, d): pool.submit(shoot, n, *j[:3], d, *j[3:]) for n, j in jobs.items() for d in (True, False)}
        shots = {n: {d: wait[n, d].result() for d in (True, False)} for n in jobs}
    small = {d: i.resize((round(i.width * .71429), round(i.height * .71429)), Image.LANCZOS) for d, i in shots["three"].items()}
    replace("card", [(shots["one"], (70, 82)), (shots["three"], (850, 82)), (shots["done"], (1630, 82))])
    replace("levels", [(shots["levels"], (82, 76))])
    replace("hero", [(small, (1656, 366))])


if __name__ == "__main__":
    main()
