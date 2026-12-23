#!/usr/bin/env python3
"""Randomized visual test for waypad under headless sway (VM).

Sends seeded random keys/text into the running app and captures a grim
screenshot after every step. Screenshots are pulled back to the host
for blank/broken-frame analysis. Never touches the user's desktop.
"""
import os
import random
import shutil
import subprocess
import sys
import time

seed = int(sys.argv[1]) if len(sys.argv) > 1 else 42
steps = int(sys.argv[2]) if len(sys.argv) > 2 else 40
base = os.path.expanduser("~/tmp/waypad-test")
# Per-seed dir so overlapping runs never clobber each other's shots.
outdir = os.environ.get("WAYPAD_VIS_DIR") or os.path.join(base, "visual")
shutil.rmtree(outdir, ignore_errors=True)
os.makedirs(outdir)

env = dict(os.environ)
rnd = random.Random(seed)

CHORDS = [
    ("ctrl+d",), ("ctrl+z",), ("ctrl+y",), ("ctrl+a",),
    ("shift+Down",), ("shift+Right",), ("ctrl+alt+Down",),
    ("ctrl+Tab",), ("ctrl+slash",),
]
KEYS = [
    "Left", "Right", "Up", "Down", "Home", "End", "Page_Up",
    "Page_Down", "BackSpace", "Delete", "Return", "Tab", "Escape",
    "F2",
]
TEXTS = ["abc ", "hello world\n", "x", "foo bar ", "12345", "\n\n",
         "the quick brown fox ", "(){}[] ", "\tindent "]


def run(cmd):
    return subprocess.run(cmd, env=env, capture_output=True, text=True)


def do_action():
    kind = rnd.randrange(10)
    if kind < 3:
        run(["wtype", rnd.choice(TEXTS)])
    elif kind < 6:
        run(["wtype", "-k", rnd.choice(KEYS)])
    elif kind < 9:
        chain = rnd.choice(CHORDS)[0]
        # wtype chord syntax: -M ctrl -k d -m ctrl
        parts = chain.split("+")
        args = []
        for mod in parts[:-1]:
            args += ["-M", mod]
        args += ["-k", parts[-1]]
        for mod in reversed(parts[:-1]):
            args += ["-m", mod]
        run(["wtype"] + args)
    else:
        # Open the find bar, type a query, maybe press Enter.
        run(["wtype", "-M", "ctrl", "-k", "f", "-m", "ctrl"])
        time.sleep(0.15)
        run(["wtype", rnd.choice(["a", "line", "zzz", "foo"])])
        if rnd.random() < 0.5:
            run(["wtype", "-k", "Return"])
        time.sleep(0.15)
        run(["wtype", "-k", "Escape"])


app_pid = None
for line in run(["pgrep", "-x", "waypad"]).stdout.split():
    app_pid = int(line)
    break

crashed = False
for i in range(steps):
    do_action()
    time.sleep(0.25)
    shot = os.path.join(outdir, f"{i:03d}.png")
    run(["grim", shot])
    if app_pid and not os.path.exists(f"/proc/{app_pid}"):
        print(f"CRASH after step {i}")
        crashed = True
        break

print(f"seed={seed} steps={steps} crashed={crashed} shots={len(os.listdir(outdir))}")
