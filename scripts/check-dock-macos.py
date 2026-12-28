#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["Pillow"]
# ///
"""Exercise an inactive macOS bundle with real pointer movement and disposable data."""

import json
import os
import plistlib
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from PIL import Image

root = Path(__file__).resolve().parents[1]
many = sys.argv[2:] == ["--threshold"]
if not (len(sys.argv) == 2 or many) or sys.platform != "darwin":
    sys.exit("Run on an unlocked Mac with the path to the built .app.")
exe = Path(sys.argv[1]).resolve() / "Contents/MacOS/swarmyard-desktop"
if not exe.is_file():
    sys.exit("Missing Swarmyard desktop executable.")
session = subprocess.check_output(["ioreg", "-n", "Root", "-d1"])
if b'CGSSessionScreenIsLocked"=Yes' in session:
    sys.exit("Unlock this Mac before testing hover.")
out = Path(tempfile.mkdtemp(prefix="dock-evidence-"))
print(f"Dock captures in {out}", flush=True)
with tempfile.TemporaryDirectory(prefix="dock-native-") as name:
    home = Path(name)
    db = home / "fixture.db"
    cfg = home / "config.yaml"
    cfg.write_text(
        (root / "config/default.yaml").read_text()
        + "\napp: {live_card: true, card_style: dock_right, dock_hover: true, auto_update: false}\n"
    )
    (home / "dock-place.json").write_text("[1700,330]")
    con = sqlite3.connect(db)
    for src in ["schema", "state", "live", "usage", "swarm"]:
        con.executescript((root / "src/store" / f"{src}.sql").read_text())
    now = int(time.time() * 1000)
    con.execute("insert into notifications values (?,?)", ("onboarding:1", now))
    version = plistlib.loads((exe.parents[1] / "Info.plist").read_bytes())[
        "CFBundleShortVersionString"
    ]
    issues = [
        ["codex", "needs_you", "Open Codex once and sign in, then set it up here", []]
    ]
    key = "setup:" + version + ":" + json.dumps(issues, separators=(",", ":"))
    con.execute("insert into notifications values (?,?)", (key, now))
    for news in json.loads((root / "config/model-news.json").read_text()):
        con.execute(
            "insert into notifications values (?,?)",
            ("model-update:" + news["id"], now),
        )
    con.execute("insert into runs(id,created_at) values(1,?)", (now - 138000,))
    con.execute(
        "insert into run_task values (1,'/example/storefront','Improve product search')"
    )
    for i, (task, origin, model, effort, seconds) in enumerate(
        [
            ("Polish the search field", "openai", "astra", "high", 138),
            ("Check keyboard shortcuts", "anthropic", "opus", "xhigh", 106),
            ("Test the empty state", "google", "neon", "medium", 59),
        ],
        1,
    ):
        con.execute(
            "insert into agents(id,run_id,step,model,origin,token_hash,role,last_seen) values(?,1,?,?,?,randomblob(32),'worker',?)",
            (i, str(i), model, origin, now),
        )
        con.execute(
            "insert into agent_work values(?,?,?,?,?,?)",
            (
                i,
                task,
                effort,
                now - seconds * 1000,
                now if i == 3 else None,
                1 if i == 3 else None,
            ),
        )
    if many:
        for i, (project, goal, step) in enumerate([
            ("storefront", "Improve product search", "Polish the search field"),
            ("mail-guide", "Review the mail guide", "Check incoming mail"),
            ("checkout", "Keep cart quantities", "Test cart updates"),
            ("docs", "Refresh the examples", "Verify code samples"),
        ], 1):
            started = now - (5 - i) * 30_000
            if i > 1:
                con.execute("insert into runs(id,created_at) values(?,?)", (i, started))
                con.execute(
                    "insert into agents(id,run_id,step,model,origin,token_hash,role,last_seen) "
                    "values(?,?,'1','opus','anthropic',randomblob(32),'worker',?)",
                    (i + 2, i, now),
                )
                con.execute("insert into agent_work values(?,?,'medium',?,NULL,NULL)",
                            (i + 2, step, started))
            con.execute(
                "insert into swarms(run_id,goal,project,plan_json,weekly_share,state,"
                "progress_at,started_at) values(?,?,?,'{}',10,'running',?,?)",
                (i, goal, "/example/" + project, now, started),
            )
            tasks = [(i + 2, step, "running")] if i > 1 else [
                (1, step, "running"), (2, "Check keyboard shortcuts", "running"),
                (3, "Test the empty state", "done"),
            ]
            for agent, title, state in tasks:
                con.execute(
                    "insert into swarm_tasks(run_id,step,round,agent_id,state) values(?,?,1,?,?)",
                    (i, title, agent, state),
                )
    con.commit()
    con.close()
    db.chmod(0o600)
    cfg.chmod(0o600)
    env = {
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "HOME": name,
        "SWARMYARD_CONFIG": str(cfg),
        "SWARMYARD_DB": str(db),
        "TMPDIR": os.environ.get("TMPDIR", "/tmp"),
    }
    helper = home / "check"
    subprocess.run(
        ["swiftc", Path(__file__).with_suffix(".swift"), "-o", helper], check=True
    )
    proc = subprocess.Popen([exe], cwd=home, env=env)
    try:
        if many:
            import threading

            def finish_fourth():
                for _ in range(160):
                    if (out / "ready").exists():
                        with sqlite3.connect(db) as update:
                            ended = int(time.time() * 1000)
                            update.execute("update swarm_tasks set state='done' where run_id=4")
                            update.execute("update agent_work set ended_at=? where agent_id=6", (ended,))
                            update.execute("update swarms set state='done',finished_at=? where run_id=4", (ended,))
                        return
                    time.sleep(.1)

            transition = threading.Thread(target=finish_fourth, daemon=True)
            transition.start()
        args = [helper, str(proc.pid), out] + (["--threshold"] if many else [])
        subprocess.run(args, check=True, timeout=30)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=6)
    for name in ("rest", "peek", "row", "leave"):
        with Image.open(out / (name + ".png")) as image:
            lo, hi = image.convert("L").getextrema()
            if hi - lo < 40:
                sys.exit(f"Empty capture at {name}. Check Screen Recording access.")
print(
    "Inspect enter, opening, peek and row against docs/plans/swarm-dock/index.html before installing."
)
