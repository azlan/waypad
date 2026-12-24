# Headless GUI testing (Waypad, host sway)

How to smoke-test the Wayland GUI without touching the user's
desktop session: a private headless sway instance + screenshots +
synthetic input + assertions on saved state. Distilled from the
LSP smoke test (2026-12-24).

## Install the tools

```sh
pkexec dnf install -y sway grim wtype   # Fedora; wdotool is usually present
sway --version; grim -h; wtype --help   # sanity check
```

`sway` provides the isolated compositor, `grim` screenshots,
`wtype`/`wdotool` synthetic keyboard/pointer input.

## Isolation rules (never skip)

- Own `XDG_RUNTIME_DIR` (mode 700) so the socket never collides
  with the real session.
- Own `WAYPAD_CONFIG_DIR` / `WAYPAD_DATA_DIR` so session state and
  backups are scratch, and the final `session.json` is assertable.
- Only kill PIDs you launched (record `$!`); never `pkill -f`
  (pattern matching can hit the user's own Waypad).
- Input tools must target the headless display explicitly:
  `WAYLAND_DISPLAY=wayland-N` of *your* sway, and for wdotool
  `--backend wlr-protocols`. Without the forced backend, wdotool
  falls back to the KDE/libei portal and sends keys to the real
  desktop.

## Recipe

```sh
export XDG_RUNTIME_DIR=/tmp/opencode/waypad-run
mkdir -p "$XDG_RUNTIME_DIR"; chmod 700 "$XDG_RUNTIME_DIR"
: > /tmp/opencode/sway.conf   # empty config: defaults, 1280x720 headless

setsid env WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 \
  WLR_RENDERER=pixman sway -c /tmp/opencode/sway.conf \
  > /tmp/opencode/sway.log 2>&1 &
echo $! > /tmp/opencode/sway.pid
sleep 3
ls "$XDG_RUNTIME_DIR"        # discover wayland-N (sway picks the number)

export WAYLAND_DISPLAY=wayland-1   # the one just discovered
export WAYPAD_CONFIG_DIR=/tmp/opencode/lspcfg
export WAYPAD_DATA_DIR=/tmp/opencode/lspdata
setsid ~/.local/bin/waypad /path/to/fixture.txt \
  > /tmp/opencode/waypad.log 2>&1 &
echo $! > /tmp/opencode/waypad.pid
sleep 4

grim /tmp/opencode/shot.png  # evidence; view it or diff pixels with PIL
```

Cleanup: `kill` the recorded sway/waypad PIDs (and any helper
daemons). Verify with `pgrep -x sway` that only the user's own
processes remain.

## Driving input

**Keyboard — use `wdotool prime`.** Per-invocation virtual
keyboards (`wtype -k Down`, `wdotool key …`) race seat setup:
the first keypress after launch is consistently eaten, and later
ones are flaky. Hold the virtual seat alive, then send keys:

```sh
setsid wdotool --backend wlr-protocols prime >prime.log 2>&1 &
echo $! > /tmp/opencode/prime.pid
sleep 1   # log says "ready"

wdotool --backend wlr-protocols key Down
wdotool --backend wlr-protocols key F12
wdotool --backend wlr-protocols key ctrl+q
```

`unset DISPLAY` in these shells so nothing falls back to the
user's X11/KDE session.

**Pointer** works the same way (`--backend wlr-protocols`,
prime running):

```sh
wdotool --backend wlr-protocols mousemove 95 178
sleep 3   # let dwell timers / frames fire, then grim
```

- `WLR_LIBINPUT_NO_DEVICES=1` makes sway ignore evdev/uinput
  devices, so a python-uinput keyboard will *not* reach apps;
  virtual-keyboard protocols are the path in.
- Pointer coordinates are output pixels (headless default
  1280x720). Derive targets from a first screenshot (read it
  back with the file tool) rather than guessing blind.
- Dwell-style features only progress on drawn frames (caret
  blink wakes the loop ~2x/s when activated); wait 2–4 s
  between action and screenshot.

## Assertions (state over pixels)

Screenshots are evidence, not the assertion. Prefer:

1. **Saved state** — quit with Ctrl+Q, then parse the isolated
   `session.json` (caret, tabs, settings, dirty flags) with
   python `json`. This caught/verified caret moves exactly.
2. **Pixel checks** — PIL is available (`python3 -c "import PIL"`).
   Count/scan for expected colours (e.g. diagnostic red
   `(>150, <90, <90)`) and their bounding box; a blank render
   has ~1 colour.
3. **Processes** — after quit, assert helpers are gone
   (`pgrep -af fake_lsp` etc.) to catch orphaned servers.
4. **App log** — Waypad's stderr file should stay free of
   panics; scan it.

## Fixtures

Copy fixtures into scratch (`/tmp/opencode/...` preferred) —
never edit repo or user files. For protocol-driven features,
prefer a fake server/process you control (LSP smoke used a
python fake via `WAYPAD_LSP_GO="python3 /tmp/opencode/fake_lsp.py"`)
so behaviour is deterministic; add one real-tool run (e.g.
installed `gopls`) where the point is interop.

## Gotchas learned

- First synthetic keypress after launch is eaten (seat/keymap
  enter race) — prime + a throwaway keypress absorbs it.
- `wdotool mousemove X Y click 1` is a usage error in this
  wdotool; it is `mousemove` + a separate `click 1` command.
- Sway keeps the same `wayland-1` name across restarts in a
  reused runtime dir; stale sockets make the number ambiguous
  — check `ls "$XDG_RUNTIME_DIR"` after each start.
- Window layout in screenshots: CSD titlebar (32) + menu (26)
  + toolbar (30) + tab strip (30) puts the editor at y≈118;
  gutter ≈ 50 px. Verify against the screenshot before
  computing click/dwell coordinates.
- Empty sway config means no keybindings of its own interfere;
  all keys reach the focused window.
