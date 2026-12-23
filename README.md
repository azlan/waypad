# waypad

A fast, small text editor for Wayland, written in Rust with a
hand-made GUI: raw Wayland protocol + Cairo (SHM painting), no GUI
toolkit. The widget toolkit is reused from the sibling hhd project
(`crates/hhd-wayland/src/ui.rs`, MIT) and vendored in
`crates/waypad/src/ui.rs`.

**The headline feature is persistent buffers**: every open buffer,
including unsaved changes, survives a restart of the application -
like familiar editors and Sublime Text.

## Features

- **Large-file mode** - tabs over 64 MB disable syntax highlighting,
  bracket matching, word wrap and match collection automatically;
  above 512 MB files open as a read-only preview that can never be
  saved over the original.
- **Persistent buffers** - unsaved edits, carets, selections,
  scroll positions, tab order and the pane layout are all restored
  on the next launch. Backups are written continuously while you
  type, so even a crash or `kill -9` keeps your text.
- **Tabbed files** with a close button, middle-click close and
  overflow scrolling.
- ** icon toolbar** (Cairo-drawn icons): new, open,
  save, save as, close, cut/copy/paste, undo/redo, find/replace,
  zoom, word wrap, split views - with hover tooltips.
- **Multiple panes** - split right/down, drag the splitter to
  resize, move tabs between views, merge a pane back.
- Editing: undo/redo (grouped like familiar editors), selection (mouse,
  shift+arrows, double-click word, triple... line via menu),
  word-wise navigation/deletion, smart Home, page up/down,
  clipboard cut/copy/paste, UTF-8 text with tabs.
- **Multi-cursor (Sublime-style)**: Ctrl+D adds the next occurrence
  of the selection, Ctrl+click places extra carets,
  Ctrl+Alt+Up/Down stacks carets, Ctrl+Shift+L splits a selection
  into lines; typing/deleting/pasting applies at every caret as a
  single undo step, Esc collapses back to one.
- Line endings preserved (LF / CRLF / CR) and UTF-8 BOM handling.
- Find / replace with match case and whole word, wrap-around, and
  **Find in Files**: recursive directory search with a clickable
  results pane that jumps to each hit.
- Go to line, zoom, light/dark theme, line-number toggle.
- Session state is a plain JSON file you can inspect:
  `~/.config/waypad/session.json`; backups live in
  `~/.local/share/waypad/backups/`.

## Build and run

```sh
cargo build --release -p waypad
./target/release/waypad            # restores your session
./target/release/waypad file.txt   # plus this file as a tab
./target/release/waypad --no-session   # ephemeral (no state touched)
```

Requires a Wayland compositor and the system libraries `wayland-client`,
`cairo`, `xkbcommon` (same runtime deps as hhd's Wayland frontend).

### Multi-cursor (Sublime parity)

Implemented: Ctrl+D next occurrence, Ctrl+K Ctrl+D skip occurrence,
Ctrl+click carets, Ctrl+Alt+Up/Down stacking, Ctrl+Shift+L split
selection into lines, paste distributes clipboard lines across the
cursors (chunks when there are more lines, cycling when fewer), copy
joins the selections with newlines, every multi-edit is one undo step,
Esc collapses back to a single cursor.

Rectangular/column selection is available with Alt+drag or
middle-drag: one cursor per row, typing edits every row.

Ctrl+U removes the most recently added cursor; the Ctrl+K chord has
Ctrl+D (skip occurrence), Ctrl+U / Ctrl+L (uppercase / lowercase) and
Ctrl+K / Ctrl+Backspace (kill to line end / start). The viewport
tracks every caret, so a newly added cursor is scrolled into view.

## Keyboard shortcuts

| Chord | Action |
| --- | --- |
| Ctrl+N / Ctrl+O | new tab / open file |
| Ctrl+S / Ctrl+Shift+S | save / save as |
| Ctrl+W | close tab |
| Ctrl+Shift+T | reopen closed tab |
| Ctrl+Q | quit |
| Ctrl+Z / Ctrl+Y | undo / redo |
| Ctrl+X / Ctrl+C / Ctrl+V | cut / copy / paste |
| Ctrl+A | select all |
| Ctrl+D | add next occurrence (multi-cursor) |
| Ctrl+Shift+D | duplicate line |
| Ctrl+Shift+L | split selection into lines |
| Ctrl+Alt+Up/Down | add cursor above/below |
| Ctrl+click | add cursor at click |
| Ctrl+/ | toggle comment |
| Ctrl+F / Ctrl+H | find / replace |
| Ctrl+G | go to line |
| Ctrl+Tab / Ctrl+Shift+Tab | next / previous tab |
| Ctrl++ / Ctrl+- / Ctrl+0 | zoom in / out / reset |
| Ctrl+Backspace/Delete | delete word left/right |

## Design

```
crates/waypad-core/   backend (no GUI deps)
  buffer.rs           line-based text buffer, char-accurate positions
  document.rs         buffer + caret/selection + undo/redo + file I/O
  session.rs          serializable session (window, layout tree, tabs)
  persist.rs          XDG paths, atomic writes, backups, crash recovery
crates/waypad/        Wayland + Cairo frontend
  ui.rs               vendored hhd widget toolkit
  editor.rs           text view rendering, hit testing, editing keys
  app.rs              panes/tabs/layout, menus, find bar, dialogs,
                      session wiring
  main.rs             Wayland plumbing and event loop
```

Persistence works in two layers: the JSON session (what was open,
where the carets were) and one backup file per modified buffer (what
was typed). Both are written atomically from the same autosave tick,
so they never disagree. On startup, session tabs prefer their backup
over the file on disk; leftover backups from a crash are recovered as
extra tabs instead of being deleted.

See `AGENTS.md` for the full design notes and the implementation
plan.

## Large files

Files are loaded into memory as lines, so the practical editing
limit is hundreds of megabytes. Above 512 MB a file opens as a
bounded, **read-only preview** (first 8 MB, clearly marked in the
status bar) instead of exhausting RAM - enough to inspect a huge log,
not to edit it. Full multi-gigabyte editing needs memory-mapped
loading, a piece table and virtualized rendering: the core already
has a streaming `probe_file` (size, line count, UTF-8/binary check in
constant memory) and a memory-mapped read-only source with a line
index (`LargeFile`) as the first pieces of that architecture.

## Known gaps

- No horizontal scrollbar (wheel/keyboard scroll both axes), no
  drag-and-drop, no multi-line search.
- No custom client-side decorations: the window relies on the
  compositor's server-side titlebar (KWin, sway, weston, ...). On
  GNOME/Mutter the window is undecorated (move with Super+drag,
  close with Ctrl+Q).
- A second concurrent instance runs without persistence (the first
  instance owns the session lock).
- Non-UTF-8 encodings are supported for UTF-16 and ISO-8859-1 only;
  anything else is decoded lossily as UTF-8.
