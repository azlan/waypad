# AGENTS.md — Waypad (Wayland text editor)

Project knowledge and design for coding agents. Read this before
changing code. Keep it in sync when architecture decisions change.

## What this is

**Waypad** is a fast and small text editor for Wayland, written in
Rust with a hand-made GUI: raw Wayland protocol (SHM painting), no
toolkit (no GTK/Qt/egui). The GUI widget toolkit is the shared
**waygui** crate (sibling repo `../waygui`, MIT;
originally hhd's `ui.rs`, evolved here) — `crates/waypad/src/ui.rs`
is now a re-export shim over it, and hhd-wayland does the same, so
all three programs share one implementation. Sibling checkouts
(waypad/waypaint/hhd/waygui side by side) are required for the
path dependency to resolve.

Top-priority feature: **persistent buffers**. Every open buffer
(file-backed or untitled, clean or modified) survives a program
restart, including unsaved changes, carets, scroll positions, the
tab order and the pane layout. This mirrors editors like Sublime Text.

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
  lsp.rs              LSP protocol model: Content-Length framing,
                      UTF-16<->char positions, file URIs, message
                      builders/parsers, known-server table + PATH
                      resolution (pure; no processes)
crates/waypad/        FRONTEND (Linux/Wayland): raw Wayland
  ui.rs               re-export shim: the toolkit is the shared
                        waygui crate (sibling repo ../waygui)
                      (buttons, fields, combos, menus, dialogs,
                      splitters, scroll regions)
  editor.rs           text editor view: rendering (gutter, text,
                      selection, caret, diagnostic squiggles), hit
                      testing, key handling
  lsp_client.rs       LSP client: spawns external language servers
                      (one per command+root), reader threads, hub
                      diffing open buffers into didOpen/Change/Close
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
- `session.json` stores: window size/maximized and the compositor
  session id (window position restore through xdg-session-management-v1
  where supported - see below), the pane layout tree
  (`Leaf(pane)` / `Split { dir, ratio, first, second }`), each pane's
  tab list and active tab, the folder sidebar (root, expanded dirs,
  scroll, width, visibility - per window, in `WindowState` for
  slots; an ephemeral second CLI instance restores the snapshot
  tabs but not the folder), and per tab: id, path, title, dirty flag,
  backup file name, caret/anchor (line, col), scroll offsets, line
  ending. `#[serde(default)]` everywhere so old sessions still load.
- A **modified** buffer's full text is written to its backup file
  (write temp + rename = atomic) shortly after edits settle and on
  exit/save/close transitions. Saving the file deletes the backup.
  Exception: mapped (huge) documents back up a piece journal
  instead (see Known gaps).
- `session.json` is written atomically at the same moments (and on
  structural changes: open/close/split/move tab), so the backup
  names referenced by the session always exist for dirty buffers.
- Startup: load session, then per tab prefer the backup (dirty) over
  disk, falling back to the file path. Orphan backup files newer
  than `session.json` (crash between writes) are recovered as extra
  unsaved tabs. Backups referenced by nothing and older are removed.
- Exit (Ctrl+Q) persists everything in every window. Closing a
  window individually (Close Window, titlebar ×, compositor close)
  instead discards that window's saved state - session/slot file
  and its backups - so it is not restored next launch; other
  windows are unaffected. Exception: if it is the only running
  window (no live sibling pid), closing it any way saves like
  Exit. A crash/kill runs no shutdown, so its
  backups still recover. A clean tab has no backup and is simply
  re-opened from disk.
- Multiple windows: one process per window. The primary window
  persists to `session.json` as above; each extra window (File >
  New Window, or a restored slot) persists a `WindowState` to
  `config/windows/<id>.json` and shares the backup dir. Running
  windows register pids in `windows/<id>.pid`; a launching primary
  spawns `--window <id>` children for slots without a live pid
  (adopting the first dead slot if `session.json` is missing).
  Exit (Ctrl+Q) SIGTERMs every sibling pid (handled as a graceful
  save-and-exit in `main`); Close Window closes only its own
  window and discards its slot (or `session.json` for the primary,
  including an adopted slot - see `discard_window_state`), unless
  it is the only running window (`only_running_window`), when it
  saves like Exit. With siblings running and unsaved changes in
  the window, Close Window first asks (Save & Close / Discard &
  Close / Cancel): discarding is permanent because the discarded
  state is not restored later. Save writes file-backed tabs and
  walks untitled ones through Save-As pickers
  (`pending_close_window_save` resumes the close on completion;
  cancelling the picker aborts it). Slot
  windows never take the session flock, orphan
  recovery, or shared-backup cleanup (the primary's cleanup keeps
  slot-referenced backups and is skipped while any slot process is
  alive), but each adopts its own compositor session id for
  position restore (see below).

### Window position (xdg-session-management-v1)

Wayland toplevels cannot set or read their screen position, so position
restore goes through the compositor: the optional
`xdg_session_manager_v1` global (KWin today) remembers the window's
state. `session_mgmt.rs` holds bindings generated from the vendored XML
in `crates/waypad/protocols/` (wayland-protocols 0.32 ships the XML but
no module; `wayland-scanner` + `wayland-backend` are direct deps for
that). Flow: on the `Created` event the compositor's session id is
stored in `session.json` (`window.session_id`) and saved by the normal
autosave; the next launch calls `get_session(Reason::Launch, id)`
then `restore_toplevel` (instead of `add_toplevel`) *before the first
commit*. Two invariants: only an instance whose saved id is its own
may pass it (`App::may_adopt_session`: the flock holder, or a slot
window with its slot-persisted id - `get_session` with an in-use id
is a protocol error, and an ephemeral second CLI instance's
snapshot merely copies the primary's id, so it never adopts), and
a restored toplevel suppresses the session's own maximize request
because the compositor-restored state wins. Size/maximized restore
needs no protocol: they ride in `session.json`/the slot file.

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
offers them (KWin/sway/…), custom CSD titlebar otherwise (no
decoration manager, or ClientSide mode forced): drawn min/max/
close buttons, drag-to-move, double-click title to maximize, and
8px edge-resize bands with matching cursors. Layout per frame:

```
menu bar (File Edit Goto View Tabs Encoding Help; navigation --
quick open, LSP definition/references/hover, line/bracket,
bookmarks -- lives in Goto, Alt+G)
toolbar (drawn icons, hover tooltips)
pane area ── layout tree of panes separated by draggable splitters
  each pane: tab strip (tabs + ×) over the editor view
find/replace bar (when open)
status bar (Ln, Col | Sel | lines | encoding | line ending | "Modified")
```

- Editor view draws: line-number gutter, current-line highlight,
  selection, text (tabs expanded to the configured `tab_width`
  stops, default 4), blinking caret, scrollbars optional. Scrolling is pixel-based, clamped. The caret
  blinks only while the window is activated; a blink restores a
  snapshotted caret band in the spare SHM buffer and presents it
  with band-only damage (first blink after a full frame copies the
  front buffer over once), so idle CPU is ~0.
- Tabs: press-activated, × closes, middle click closes.
  Double-clicking empty strip space opens a new tab. Tab context
  actions live in the Tabs menu and the tab right-click menu
  (Close/Move/Mirror operate on the clicked tab).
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
- File dialogs are in-app (`waypad-core::filepicker` model +
  `draw_file_picker`): a minimal browser with a directory list
  (name + size columns, unsorted by default; clicking the Name or
  Size header sorts, again flips direction), a name field and wheel
  scrolling, drawn with the toolkit's `dialog()` frame. No
  portal/GTK dependency - the release binary stays small.

## Build / test / run

```sh
cargo build -p waypad-core -p waypad      # debug
cargo test -p waypad-core                 # backend tests (no GUI)
cargo test -p waypad -p waypad-core
cargo run -p waypad -- file1.txt          # needs a Wayland session
```

GUI testing: see the `vm-gui-testing` skill; on Linux prefer a
headless sway (grim + wtype) so the user's desktop is not disturbed.
Long randomized GUI batches must be monitorable: have the driver
append one progress line per run (seed, steps, crash flag) to a log
file on the VM, readable any time over ssh. (First batch relied on
buffered ssh output and showed nothing until the end.)
Assert persistence by editing, killing the app, restarting and
comparing buffer content.

Diagnosing latency: draw-time probes only measure rendering; a
delay the user sees may live in the event loop (when the next frame
is scheduled). Measure event-to-commit latency in the real loop via
WAYLAND_DEBUG timestamps, and treat an exactly periodic gap (e.g.
~530 ms) as a timer wakeup, not as noise from your scripting.

## Plan (stages)

- [x] git init, workspace scaffolding
- [x] Stage 1: core buffer + document (undo, selection, line endings)
- [x] Stage 2: session model + persistence (backup/session files,
      orphan recovery) with unit tests
- [x] Stage 3: Wayland plumbing (window, SHM double buffer, input,
      clipboard) + shared waygui widgets
- [x] Stage 4: editor view (render, caret, selection, scrolling,
      typing, shortcuts)
- [x] Stage 5: tabs, multipane splits, menus, find/replace, dialogs
- [x] Stage 6: session wiring in the frontend (restore + autosave),
      README, GUI smoke test

Known gaps / next: none for file size/encoding — huge files in
every supported encoding (UTF-8 ±BOM, any line endings, UTF-16
LE/BE, Latin-1) open mapped and editable: plain UTF-8/LF maps
directly, everything else through `TranscodedSource` (a
transcoding ByteSource presenting LF-normalized UTF-8; mixed
endings unify to the dominant style on save). The bounded
read-only preview remains only as a fallback if a huge file
cannot be mapped at all. Huge mapped documents back up edits as a piece journal
(`PieceTable::write_journal`: piece list + add buffer, replayed
over the on-disk file after a length+fingerprint check; rebased
onto the saved file by `Document::rebase_mapped` on save) instead
of full-text backups — orphan recovery skips journals (they need
their original file), and an externally changed file invalidates
the journal. Syntax highlighting stays a hand-written
lexer: accurate enough, and it keeps the binary small and startup
fast. Multi-GB editing itself is done: chunked line index
(`largefile::LineIndex`), chunked `PieceLines` with edit resync,
blocked line counts (8 B/line with `u64` per-line counts so single lines can exceed 4 GiB chars, replacing the 24 B/line treap),
and `TextBuffer::from_source` over a `MappedFile` piece-table
source (`Document::open_mapped`, temp+rename in-place saves);
measured on a 1 GiB / 14.4M-line tmpfs file: open 576 ms,
stream-save 508 ms.

## Shared documents (Tab.doc_id -> DocumentStore)

Done: every tab holds a `DocId` into `App.docs` (core
`DocumentStore`, reference-counted); the store is the single owner.
`Tab::doc`/`doc_mut` resolve through it, free functions
(`draw_pane`, `draw_mirror`, `sync_tab_backups`, `ctx_items`,
`tab_title`/`tab_width`) take the store next to the pane, and
session snapshot/restore go through the handles. Closing a tab
moves its reference to the reopen history; eviction from the
history (or removing a pane with tabs) releases it and frees the
document at the last reference. Two tabs can share one document
(`docs.acquire`): **Mirror to Other View** creates exactly that —
a real, editable tab in the other pane sharing the source tab's
`DocId` (marked ⇄ in the strip), with its own scroll and view
caches but the one shared caret/selection/undo. Closing a mirrored
tab closes only the view (no save prompt while another view lives);
merging its pane drops the view instead of moving it. Session
snapshots write both tabs with the same document id, and restore
re-acquires the first restored document for the second view
(`restore_tab`'s shared-docs map) instead of reopening the file.

## Language servers (LSP client)

Waypad is an LSP *client*: it spawns external servers per buffer
language (table in core `lsp.rs`: rust-analyzer, clangd, gopls,
pyright-langserver/pylsp, typescript-language-server, jdtls,
lua-language-server; resolved on PATH, overridable per language via
`WAYPAD_LSP_<LANG>`, wholly disabled by `WAYPAD_DISABLE_LSP=1` or
View > LSP, persisted as `EditorSettings.lsp_enabled`).

- One child per (command line, workspace root): root = folder
  sidebar if open, else the file's directory. Full-document sync
  (`didOpen`/`didChange`/`didClose`/`didSave`); changes debounce
  300 ms in the hub (`lsp_client.rs`). The hub diff is recomputed
  from the live tab set each tick, so open/close/save-as/reload/
  mirror need no per-site hooks beyond `didSave` on save.
- Syncable means: file-backed, known server binary found, not
  read-only/mapped/large. A missing or crashing server degrades to
  a one-line status note and never blocks editing; spawn failures
  are remembered per session (no respawn loop), exit of a server
  is surfaced once via the status bar.
- Transport: reader thread per server parses `Content-Length`
  frames, auto-replies null to server->client requests
  (`workspace/configuration` gets one null per item), and pokes a
  wake pipe polled alongside the Wayland fd in `dispatch_timed`,
  so responses wake the loop with no idle polling. Diagnostics
  arrive as squiggles + status counts; hover is pointer-dwell
  (~700 ms) or Edit > Show Hover at the caret; go-to-definition
  is F12 / Edit menu / editor context menu (Ctrl+click stays
  multi-cursor); find-all-references is Shift+F12, shown in the
  Find-in-Files results panel (hits carry the caret word as the
  find query so OpenHit selects the symbol). Positions convert
  UTF-16<->char per line in core.
- Tests must not spawn real servers: the hub's `allow_spawn` is off
  under `cfg(test)` (the app only syncs from its event-loop tick,
  which tests never run); protocol is covered with a fake python
  server in `lsp_client` tests, app effects in `app` tests.

## Conventions

- Versioning: semver in `[workspace.package] version` (Cargo.toml),
  surfaced by `waypad --version` and the About dialog; releases are
  tagged `vX.Y.Z` (the first is v0.1.0).
- Rust 2021, `cargo fmt` style, no `unsafe` except the Wayland/FFI
  boundary (poll, pipes, from_raw_fd), matching hhd's style.
- Keep files focused; prefer adding to the right crate over a new one.
- Code comments explain *why*, not *what*.
