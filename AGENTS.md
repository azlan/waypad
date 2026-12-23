# AGENTS.md — waypad (Wayland text editor)

Project knowledge and design for coding agents. Read this before
changing code. Keep it in sync when architecture decisions change.

## What this is

**waypad** is a fast, small text editor for Wayland, written in
Rust with a hand-made GUI: raw Wayland protocol + Cairo (SHM
painting), no toolkit (no GTK/Qt/egui). The GUI widget toolkit is
reused from the sibling project **hhd** (`../hhd`,
`crates/hhd-wayland/src/ui.rs`, MIT) and vendored as
`crates/waypad/src/ui.rs` with attribution.

Top-priority feature: **persistent buffers**. Every open buffer
(file-backed or untitled, clean or modified) survives a program
restart, including unsaved changes, carets, scroll positions, the
tab order and the pane layout. This mirrors  Sublime Text
behaviour.

## Workspace layout (strict backend/frontend split)

```
crates/waypad-core/   BACKEND, platform-agnostic, zero GUI deps
  buffer.rs           line-based TextBuffer: Pos {line, col in chars},
                      insert/delete/slice, word/line navigation
  document.rs         Document = TextBuffer + path + caret/anchor +
                      undo/redo + dirty + line-ending handling
  session.rs          serde session model: window, pane layout tree,
                      per-pane tabs, caret/scroll, settings
  persist.rs          XDG paths, atomic session.json save, per-buffer
                      backup files, crash-orphan recovery
crates/waypad/        FRONTEND (Linux/Wayland): raw Wayland + Cairo
  ui.rs               VENDORED from hhd: immediate-mode widget toolkit
                      (buttons, fields, combos, menus, dialogs,
                      splitters, scroll regions)
  editor.rs           text editor view: rendering (gutter, text,
                      selection, caret), hit testing, key handling
  app.rs              application model: panes/tabs/layout tree,
                      menus, find bar, dialogs, session wiring
  main.rs             Wayland plumbing (registry, xdg-shell, SHM
                      double buffer, seat/keyboard/pointer, clipboard,
                      event loop) + entry point
```

Rules: the frontend never re-implements text semantics that belong
in core (editing, undo, word boundaries, persistence format).
`waypad-core` must stay GUI-free and unit-testable on any platform.

## Persistence design (the load-bearing feature)

Paths (XDG, overridable for tests with `WAYPAD_CONFIG_DIR` /
`WAYPAD_DATA_DIR`):

- Session: `$XDG_CONFIG_HOME/waypad/session.json` (fallback
  `~/.config/waypad/`).
- Backups: `$XDG_DATA_HOME/waypad/backups/<buffer-id>.bak`
  (fallback `~/.local/share/waypad/`).

Model:

- Every open tab is a `Document` with a stable string `id`.
  File-backed buffers keep their path; untitled buffers have none.
- `session.json` stores: window size/maximized, the pane layout tree
  (`Leaf(pane)` / `Split { dir, ratio, first, second }`), each pane's
  tab list and active tab, and per tab: id, path, title, dirty flag,
  backup file name, caret/anchor (line, col), scroll offsets, line
  ending. `#[serde(default)]` everywhere so old sessions still load.
- A **modified** buffer's full text is written to its backup file
  (write temp + rename = atomic) shortly after edits settle and on
  exit/save/close transitions. Saving the file deletes the backup.
- `session.json` is written atomically at the same moments (and on
  structural changes: open/close/split/move tab), so the backup
  names referenced by the session always exist for dirty buffers.
- Startup: load session, then per tab prefer the backup (dirty) over
  disk, falling back to the file path. Orphan backup files newer
  than `session.json` (crash between writes) are recovered as extra
  unsaved tabs. Backups referenced by nothing and older are removed.
- Closing the window never loses data: exit persists everything.
  A clean tab has no backup and is simply re-opened from disk.

## Editing model

- Buffer is line-based, columns in chars (UTF-8 safe). Caret is a
  `Pos`; selection is `anchor` + caret. Vertical movement keeps a
  goal column.
- Undo/redo: per-document stack of steps; each step holds a list of
  primitive edits (start, removed, inserted) plus caret before/after.
  Consecutive typing / backspaces merge into one step until the
  caret moves or a different action breaks the group. Redo cleared
  on new edit.
- Multi-cursor: the primary cursor is `caret`/`anchor`, secondaries
  live in `extra_cursors` (core `multicursor.rs`). Edits are applied
  at every cursor from the end of the buffer backwards and recorded
  as ONE undo step. Frontend: Ctrl+D next occurrence (pattern kept in
  `multi_pattern`), Ctrl+click, Ctrl+Alt+Up/Down, Ctrl+Shift+L
  split-into-lines, Esc collapses. Undo/redo collapses to one cursor.
- Line endings: detected on load (LF/CRLF/CR), normalized internally
  to LF, restored on save. UTF-8 only for v1 (invalid bytes are
  loaded lossily; save writes valid UTF-8).

## UI model

One toplevel window, server-side decorations when the compositor
offers them (KWin/sway/…), custom CSD titlebar fallback planned for
GNOME/Mutter. Layout per frame:

```
menu bar (File Edit View Tabs Encoding Help)
toolbar (Cairo-drawn icons, hover tooltips)
pane area ── layout tree of panes separated by draggable splitters
  each pane: tab strip (tabs + × + "+" ) over the editor view
find/replace bar (when open)
status bar (Ln, Col | Sel | lines | encoding | line ending | "Modified")
```

- Editor view draws: line-number gutter, current-line highlight,
  selection, text (tabs expanded to a 4-col stop), blinking caret,
  scrollbars optional. Scrolling is pixel-based, clamped.
- Tabs: press-activated, × closes, middle click closes, "+" opens a
  new untitled buffer. Tab context actions live in the Tabs menu.
- Multipane: View > Split Right / Split Down adds a pane; splitters
  drag to resize; Tabs > Move to Other View moves the active tab;
  closing the last tab of a pane collapses the pane back into its
  sibling. Each pane has its own tab list; the active pane owns the
  keyboard.
- Keyboard: compositor key events via xkbcommon; client-side key
  repeat (delay 400 ms, 33 ms interval). Text-entry widgets in the
  toolkit consume keys first when focused.
- Clipboard through `wl_data_device` (`text/plain;charset=utf-8`,
  fallbacks text/plain, UTF8_STRING, STRING).
- File dialogs via `rfd` (xdg-desktop-portal on Wayland).

## Build / test / run

```sh
cargo build -p waypad-core -p waypad      # debug
cargo test -p waypad-core                 # backend tests (no GUI)
cargo test -p waypad -p waypad-core
cargo run -p waypad -- file1.txt          # needs a Wayland session
```

GUI testing: see the `vm-gui-testing` skill; on Linux prefer a
headless sway (grim + wtype) so the user's desktop is not disturbed.
Assert persistence by editing, killing the app, restarting and
comparing buffer content.

## Plan (stages)

- [x] git init, workspace scaffolding
- [x] Stage 1: core buffer + document (undo, selection, line endings)
- [x] Stage 2: session model + persistence (backup/session files,
      orphan recovery) with unit tests
- [x] Stage 3: Wayland plumbing (window, SHM double buffer, input,
      clipboard) + vendored ui.rs
- [x] Stage 4: editor view (render, caret, selection, scrolling,
      typing, shortcuts)
- [x] Stage 5: tabs, multipane splits, menus, find/replace, dialogs
- [x] Stage 6: session wiring in the frontend (restore + autosave),
      README, GUI smoke test

Known gaps / next: multi-gigabyte files (needs mmap + piece table +
virtualized rendering; a 512 MB open guard exists), per-instance
sessions for a second concurrent instance, and the remaining Sublime
multi-cursor nuances (Ctrl+U soft-undo, per-cursor scrolling, more
Ctrl+K chords). Syntax highlighting is a hand-written lexer; the user
suggested tree-sitter as a possible future replacement for accurate,
incremental highlighting.

## Conventions

- Rust 2021, `cargo fmt` style, no `unsafe` except the Wayland/FFI
  boundary (poll, pipes, from_raw_fd), matching hhd's style.
- Keep files focused; prefer adding to the right crate over a new one.
- Code comments explain *why*, not *what*.
