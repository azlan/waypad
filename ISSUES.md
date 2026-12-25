# Issue list (code review)

Consolidated from a full-tree review (core crate read line by line,
frontend files reviewed with the highest findings spot-checked).
`file:line` from the tree at the time of the review. Checked items
are fixed; each fix keeps the suite green.

## High

- [x] **H1. Save-As panics on multibyte names** - `app.rs:1182,1191`
  passes `name.chars().count()` to `UiState::focus_field`, whose
  contract (`ui.rs:241`) is a *byte* offset; `ui.rs:1247` then slices
  `&value[..cursor]`. Any name whose char count lands inside a
  multibyte char (`"aé"`, `"abé.txt"`, an untitled buffer) panics.
  Fix: pass `name.len()`; also clamp cursor/anchor to char
  boundaries in `text_field_impl` (row clicks rewrite the value).
- [x] **H2. Lost keyboard focus leaves keys repeating forever** -
  no `wl_keyboard::Event::Leave` handler (`main.rs:1547`
  falls through): the key release goes to the newly focused window,
  so `tick` keeps synthesizing the held key every 33 ms, and
  `ctrl/shift/alt_down` stay stuck. Repeat is also cancelled by
  *keysym* (`main.rs:1538-1545`), so pressing a modifier between press
  and release defeats the cancel.
  Fix: handle `Leave` (clear repeat, reset modifiers and xkb key
  state); store the keycode in `KeyRepeat` and compare that.
- [x] **H3. A failed save destroys the original file** -
  `document.rs:650-704` (`save_to`): non-mapped saves truncate the
  target (`File::create`) and then stream. ENOSPC, I/O error or a
  crash mid-write loses the old content; a clean buffer has no backup.
  Temp+rename is only used for mapped files.
  Fix: always write a sibling temp file and rename (keep the
  original file's permissions), except for special files/symlinks.

## Medium

- [x] **M1. Revert on a mapped huge file** - `app.rs:1491` ->
  `document.rs:758`: `reload` reads the whole multi-GB file into RAM
  and never clears `mapped`, leaving an in-memory buffer flagged as a
  mapping (later `rebase_mapped`/journal logic trusts it).
  Fix: mapped reload reopens through `open_mapped`.
- [x] **M2. Restore ignores `TabSession::dirty`** - `app.rs`
  `restore_tab`: a dirty tab whose backup is missing or stale
  silently restores as clean from disk. Fix: when the session says
  dirty but the backup could not be used, keep the tab dirty (and
  report it) instead of pretending it is clean.
- [x] **M3. Journal backup cap is a silent hole** -
  `app.rs:4355-4376`: a mapped document with >256 MiB of edits and
  >512 MiB total gets no backup at all, while AGENTS.md/README
  promise journal backups unconditionally. Fix: document the cap and
  surface it (status), or keep journaling past the cap.
- [x] **M4. Crashed second instance loses state** - `persist.rs:182-213`
  (`recover_dead_instances`): its `session.json` is never read,
  journal backups are skipped, and the namespace is deleted even
  when reads failed. Fix: restore the instance session over its
  backups before removing the namespace.
- [x] **M5. Closing a tab switches the active tab** -
  `app.rs:1414-1417` (also `1543-1546`, `1586-1589`): only the upper
  bound of `pane.active` is clamped; removing a tab left of it should
  decrement. `open_path_as:1058-1066` does it right.
- [x] **M6. Dead menu entries** - Edit > EOL Conversion and
  View > Tab Width items are drawn (`app.rs:3926-3965`) but
  `Action::SetLineEnding`/`Action::SetTabWidth` are never constructed;
  clicking does nothing.
- [x] **M7. Wheel handled twice** - `main.rs:1635-1670`: both
  `AxisDiscrete` and `Axis` act on vertical scroll (and Ctrl+zoom), so
  a mouse wheel notch scrolls/zooms twice.
- [x] **M8. Escape can't close the file picker** - the focused field
  swallows Escape (`ui.rs:1139`) and `draw_file_picker` returns before
  the dialog drain (`app.rs:6201-6203`); in OpenFolder mode nothing is
  focused, so Escape and Enter are inert.
- [x] **M9. Session sanitize is one-directional** - `session.rs:67-90`
  repairs layout->panes but not panes->layout: a pane missing from the
  layout stays invisible yet persists forever; duplicate leaves are
  not repaired either.
- [x] **M10. Huge-file restore can fall back to a full read** -
  `app.rs:4082-4097`: if `open_mapped` fails it falls back to
  `Document::open` (whole file in RAM), unlike `open_path_as`'s
  bounded preview; a `readonly` preview tab is likewise restored via a
  full open.
- [x] **M11. Replace All double-processes mirrored tabs** -
  `app.rs:3041-3066` iterates tabs instead of documents; a mirrored
  document is replaced twice (`foo`->`foobar` yields `foobarbar`) and
  the count doubles.
- [x] **M12. Save a Copy ignores read-only** - `app.rs:1328-1340`: on
  a large-file preview it writes the truncated preview buffer to the
  chosen path (`save_to` has no readonly check, unlike `save`).
- [x] **M13. Stale `UiState.active` fires a widget without a press** -
  `ui.rs:711-726`: press Save, release elsewhere, click the editor,
  release over Save -> Save fires (same for tab x and dialog buttons).
- [x] **M14. Touchpad scrolling does nothing vertically** -
  `main.rs:1652-1661` drops smooth vertical deltas below 10 with no
  accumulator, while the horizontal path accumulates.
- [x] **M15. Tab / multi-cursor editing bugs** - `editor.rs:1499`:
  tab padding from char columns, not display columns;
  `editor.rs:1500`: Tab with a selection replaces it;
  `editor.rs:1416,1427,1496`: Ctrl+Backspace/Delete and Shift+Tab use
  `replace_range`, which edits only the primary range and leaves
  `extra_cursors` stale.
- [x] **M16. Gutter is overpainted when horizontally scrolled** -
  `editor.rs:893`: the text clip starts at `rect.x`, so with
  `scroll_x > 0` text and caret paint over the line numbers.
- [x] **M17 (bounded). Blocking clipboard read in the event loop** -
  `main.rs:861-912`: up to ~4 s of poll loops while a slow clipboard
  owner writes; only one `conn.flush()` before polling.
- [x] **M18. Predictable temp image path** - `main.rs:759-769`:
  `$TMPDIR/waypad-<pid>.img` opened with truncate; a pre-created
  symlink makes the editor truncate an arbitrary user-writable file.
- [x] **M19. Restored tab whose file no longer opens** becomes an
  empty, clean buffer that keeps the path (`app.rs:4098-4102`) -
  Ctrl+S then recreates the file empty, with no error shown.
- [x] **M20. Modal dialogs don't block field keys / middle click** -
  a focused field consumes keys while a modal is open
  (`app.rs:3644-3650` + `ui.rs:1069-1105`), and middle-click closes
  tabs through dialogs (`app.rs:4578-4582`).

## Low

- [x] Auto-pairing after a word is literal (`don't` no longer becomes
  `don''`) and a quote whose closer is next steps over it.
- [x] Char literals are lexed in Rust/C/C++/Java, so `'"'` no longer
  swallows the rest of the file; lifetimes stay plain.
- [x] Undo/redo restore the dirty flag on either side of a step (a save
  is an undo boundary): undoing back to the saved text is clean again.
- [x] Dead code / doc drift removed: `display_width`, `ViewSource`,
  `file_counter`, the "order-statistic treap" comments in `buffer.rs`,
  the future-tense `docstore.rs`/`piece_table.rs` docs, `app.rs`'s
  "each tab owns a Document", `new_for_window`'s session-id claim, and
  AGENTS.md's 4-col tab claim.
- [x] Undo/redo now report the step's span (swapped for undo), a
  merged step recomputes its span, and `Document` keeps a short span
  history (`spans_since`) so the lexer keeps its checkpoints and the
  wrap cache splices every step since the last frame, even when a
  multi-action command made several edits in one batch.
- [x] Blink tick only asks for a band-only patch when nothing else is
  dirty (an event's full repaint is no longer swallowed), and a patch
  without a caret snapshot falls back to a full repaint.
- [x] Wrapped view no longer draws the inert horizontal scrollbar; the
  mapped view no longer paints raw CR/control bytes; HTML consumes a
  multi-line attribute string; `lex_html` emits non-overlapping spans;
  `starts_with`/`find_seq` no longer allocate per call.
- [x] `ensure_visible` reveals every caret horizontally; wrapped text
  reserves the scrollbar's width; a tab straddling a wrapped row start
  keeps its visible part as a whitespace marker.
- [x] A text field splices a whole multi-char key text (IME commit,
  compose) instead of its first char.
- [x] Wayland version gating: `damage_buffer` falls back to `damage`
  below wl_surface v4, `set_actions`/`release` are only called at their
  versions, and losing a seat capability now releases the device and
  clears the keyboard state.
- [x] HiDPI scale follows the outputs the surface is on (enter/leave,
  max over them) instead of whichever wl_output reported last.
- [x] The SHM buffer generation no longer wraps at 1024 (a stale
  release can never clear a live buffer's busy flag).
- [x] `scroll_x` is clamped to the widest visible line on wheel and
  scrollbar page clicks; `visual_move` keeps the goal column across
  short wrapped rows (per cursor, via the cursor goals).
- [x] `process_alive` checks the process name (a recycled pid is not a
  live window); `atomic_write_with` temp names carry a counter so two
  writes cannot collide; a drag-and-drop `wl_data_offer` is destroyed on
  leave/reject instead of leaking a server object.
## Notes (not bugs)

- `untitled_counter` is still persisted though titles are always
  "untitled" (kept for session compatibility).
- Vendored `ui.rs` widgets unused by waypad (`combo`, `radio`,
  splitters, `keys`/`take_key`, `combo_overlay`) stay for parity with
  the upstream hhd toolkit; no waypad widget relies on them.

## Round 2 (fuzzing + second review)

Deterministic fuzzing (`cargo test -p waypad-core --test fuzz_ops`)
drove random edit/move/multi-cursor sequences and checked cursor
invariants plus exact undo/redo restoration. Findings fixed so far:

- [x] Multi-cursor edits on the same line left later carets in the
  wrong place after earlier insertions/deletions shifted them
  (`edit_all`/`paste_multi` stored intermediate coordinates). All
  per-cursor edits now work on char offsets, compute the final caret
  through every accumulated delta, merge overlapping ranges (word
  deletes inside one word no longer delete twice), and preserve
  no-op cursors (e.g. Backspace at the start of the document).
- [x] `replace_range` now clamps and orders reversed bounds, remaps
  secondary carets/anchors through the edit, restores the selection
  on undo, and does not emit an empty placeholder edit. Undo steps
  keep `anchor_after` and operations that move the caret after the
  primitive edit sync the step, so redo restores the real post-op
  caret; pure-insert/pure-delete merge checks no longer merge a
  placeholder with a contiguous deletion (which had dropped text on
  undo).
- [x] `remove_empty_lines` / `remove_duplicate_lines` left an old
  selection anchor alive while setting the caret line-by-line, so
  `delete_lines` deleted from the old selection to the current line.
  They clear the anchor first (and skip out-of-range indices).
  `duplicate_line` clamps its target caret after multi-cursor edits.
- [x] Added `crates/waypad-core/tests/fuzz_ops.rs` (seeded random
  editing and multi-cursor ops, cursor validity, undo/redo roundtrip)
  and unit regressions for same-line multi-cursor carets, overlapping
  word deletes, no-op cursors, line-op caret remapping, selection
  preservation on undo/redo, and the removed-lines selection bug.

- [x] Saving a mapped document opened through a symlink truncated the
  symlink target under the live mmap (SIGBUS). Saves now resolve a
  symlink-to-regular target and atomically rename over the resolved
  target (preserving the link), use `O_EXCL` unique temp names (no
  predictable temp symlink redirection), and a failed Save-As leaves
  the document's path and dirty flag unchanged.

- [x] Persistence hardening from the review: unreaped zombie children
  are no longer treated as live (`/proc/<pid>/stat` state `Z`/`X`);
  dead-instance namespaces are only removed after every recovered
  backup was consumed (a failed read or unapplied journal keeps it),
  and recovered backups are copied into the base backup dir before
  their dead copy is dropped. Session-supplied backup names are
  validated as plain `*.bak` filenames (no path traversal), empty
  XDG/override env vars fall back to defaults, state dirs are 0700,
  atomic temp state/backup files are 0600 and created with
  `create_new` (no predictable symlink redirection), and window-state
  files/dirs get the same private modes.

- [x] Session sanitize clamps split ratios (finite, 0.05..0.95) and
  restored window sizes (320x240..16384) so corrupt JSON cannot give
  panes negative sizes or overflow SHM math; close_pane only changes
  active_pane when the closed pane was before it.
- [x] File picker canonicalizes its starting dir (relative `waypad
  src/main.rs` no longer breaks `..`), normalize preserves leading
  `..`, and refresh fills sizes when Size sort is active so navigating
  keeps the real size order.
- [x] Find in Files splits LF/CRLF/CR-only lines like the editor,
  reports correct line/column for CR files, and honours Whole word
  (`SearchOptions::whole_word`, wired from the find bar).

- [x] Auto-pair only treats quotes as literal after a word when there
  is no selection, wraps selections (including multi-line ones) with
  the caret before the closer, and only steps over a closer without a
  selection. Read-only preview documents reject every mutating method
  (menus, context menu, shortcuts, line/encoding operations) inside
  `Document`, not just the editor key path.
- [x] Right-click in an editor activates the clicked pane/tab before
  actions run; pointer presses while a menu/context menu/dialog is open
  no longer change the active pane or start splitter drags behind it.
  Keyboard copy/cut use all multi-cursor selections; menu Undo/Redo/Cut
  schedule backups; Escape closes Go To/Find on the first press; a
  dialog created mid-frame (titlebar Close, sidebar open error/mixed
  endings) is no longer overwritten; mirroring preserves preview,
  large, language, scroll and scroll_x. File picker swallows the
  second press of a double-click that navigated a directory.
- [x] Document Statistics streams pieces in constant memory
  (`TextBuffer::stats` / `Document::stats`) instead of materializing a
  mapped multi-GB file; verified against `text_stats` including invalid
  UTF-8. Added seeded lexer span fuzz + journal/transcoder fuzz tests
  (`tests/fuzz_io.rs`).
- [x] Wayland hardening: `set_buffer_scale` gated to wl_surface v3+;
  buffer/pool size math checks overflow and signed stride/pool limits;
  pointer capability loss clears drag/button state and stale cursor
  devices; repeated capabilities events do not recreate unchanged
  devices; drag-and-drop negotiates actions against `source_actions`
  and calls `finish` on a completed v3 drop; `wl_data_source::Send`
  writes on a thread so a slow reader cannot block redraw/autosave;
  cancelled data sources and replaced sessions are destroyed; ephemeral
  instances no longer create persistent compositor sessions, and a
  discarded-window close removes its session; child windows are reaped.

- [x] Fuzz round 2 (file formats + larger edit sequences):
  - `LineEnding::normalize` now converts CRLF and lone CR to LF for
    every variant, so mixed-ending files open with no stray CRs;
    `LineEnding::detect`/`dominant` count LF, CRLF and CR together
    (no-ending files default LF) instead of letting one CRLF outvote
    many LFs.
  - `open_mapped` no longer trims a complete small file's invalid
    tail and misclassifies a Latin-1 file ending in a high byte (e.g.
    0xE9) as raw UTF-8; the 64 KiB prefix retry only runs when the
    prefix actually cuts a longer file.
  - `Document::reload` refreshes a read-only preview through the
    bounded `open_preview` path (keeps it read-only/bounded).
  - `replace_range` clears undo mergeability *before* `finish_edit`
    so a line/range deletion following typing/backspace can no longer
    merge into the typing step with a stale caret snapshot (found by
    seed 36 undo fuzzing). Added `tests/fuzz_formats.rs` (encodings,
    BOM, mixed endings, mapped vs normal open/save equivalence) and
    expanded `tests/fuzz_ops.rs` seeds.

- [x] Tab/Shift+Tab on a line selection no longer drops the selection
  or leaves the caret at the start of the last edited line: indent
  shifts every affected endpoint by a tab stop, unindent subtracts the
  removed whitespace per line and keeps the selected range, with undo
  redo state synced.

## Round 3 (third review + visual testing + fuzzing)

Code review (core crate, LSP/Wayland plumbing, editor/UI), structured
visual tests under headless sway (quick open, find/replace, multi-cursor,
keyboard menus/submenus, split panes, fake LSP diagnostics, kill -9
restart), randomized visual fuzzing (seeds 101, 202; 35 steps each;
progress logged per step) and expanded deterministic fuzzing. Fixed:

- [x] `open_mapped` no longer decides UTF-8/LF from a 64 KiB prefix:
  the whole mapping is validated (no copy) before taking the direct
  path, so invalid UTF-8 or CR bytes later select transcoding and
  match `Document::open` (no char-offset or double-CR corruption).
- [x] `set_encoding(Latin1)` refuses buffers with characters above
  U+00FF (streaming check, so mapped huge files stay constant memory)
  and the Encoding menu reports the refusal instead of silently
  saving `?` replacements with a clean flag.
- [x] `Document::insert`, `paste_multi` and `replace_range` normalize
  incoming CRLF/CR to LF, preserving the LF-normalized buffer invariant.
- [x] `FrameParser::push` rejects oversized `Content-Length` values
  with checked arithmetic and resyncs on malformed headers instead of
  panicking/OOMing on a hostile LSP server.
- [x] Per-line counts use `u64` (8 B/line), removing the `u32`
  truncation on single lines longer than 4 GiB chars.
- [x] `span_of_step` computes old/new line spans from the actual
  per-edit line transitions (tracking cumulative new-line deltas)
  instead of mixing old starts with aggregate delta counts.
- [x] LSP hub: `pending_change` is keyed per `(client, uri)` and
  cleared on server death, and stale entries are purged in `sync`, so
  a dead server can no longer leave a zero-timeout entry spinning the
  event loop at 100%; diagnostics of dead servers are cleared too.
- [x] LSP client writes frames on a dedicated writer thread fed by an
  mpsc channel (reader-thread auto-replies enqueue too), so a slow
  server cannot deadlock the Wayland loop; failed sends mark the
  client dead, prune pending requests and get reported once.
- [x] LSP hub diff is per `(client, uri)` pair and materializes text
  per client that needs `didOpen`/`didChange`, so changing workspace
  roots closes the old server's view and opens the new one with real
  text instead of an empty buffer and racing diagnostics.
- [x] `--no-session` no longer acquires the session flock, so a
  persistent instance launched alongside it still owns `session.json`.
- [x] Key-repeat catch-up caps backlog after long event-loop stalls
  (one repeat per tick instead of a burst of synthetic keystrokes).
- [x] `tick` reaps only this process's `--window` child pids instead
  of `waitpid(-1)`, and `LspClient` treats `Err`/already-exited
  `try_wait` as no-kill, avoiding LSP status theft and SIGKILL to a
  recycled pid.
- [x] `restore_tab` drops an unusable journal backup and resets
  `backup_rev` so `sync_tab_backups` replaces it with a valid backup.
- [x] Global Ctrl chords (Ctrl+S/N/O/W/Q) no longer fire behind modal
  dialogs or open menus.
- [x] Sharing/mirroring is decided from *live* panes: `merge_pane`
  no longer drops a live tab because closed-tab history holds its
  `DocId`, and tab strips show `⇄` only for real live mirrors.
- [x] Text-field selection highlight is clipped to the field; find-bar
  In-files and Replace modes are mutually exclusive; Replace One
  honours Whole word; Enter in the Find-in-Files dir field runs Find All;
  find-results rows no longer overdraw the panel border.
- [x] Preview-tab reuse and split-pane merge preserve the active tab;
  sidebar resize ignores presses while a modal dialog is open;
  LSP hover dwell does not fire behind a modal.
- [x] Keyboard navigation enters and selects submenu items (Right or
  Return enters, Up/Down navigate, Left closes, Return executes),
  distinguished from pointer-hover submenus.
- [x] Added regression tests for all of the above plus seeded
  `FrameParser` chunk fuzzing and expanded `fuzz_ops` seeds; full suite
  green (331 passed).

## Round 4 (post-pull review + visual testing + fuzzing)

Reviewed the pulled commits (`b6e2574` bounded shared-grace LSP
shutdown, `943f7e6` adjustable sidebar font, `da05f4b` gutter text
pad), plus headless-sway visual testing, keyboard fuzzing (seeds
303, 404; 30 steps each) and `kill -9` restore. Fixed:

- [x] `reap_briefly` and its unit test no longer claim that the event
  loop reaps killed LSP children via `waitpid(-1)`: `tick` only reaps
  this process's `--window` children, so a slow-to-die child is
  bounded to one zombie reaped by init on exit.
- [x] Verified visually: 2px gutter pad, sidebar font 8..24 via
  `Ctrl+Alt+=/-/0` and View menu (header/row heights scale, editor
  zoom stays independent), shared-grace shutdown of a hung LSP server
  (window closed in ~0.3 s, no lingering server), 0 crashes/blank
  frames/panics across both fuzz seeds, and exact settings/tab restore
  after `kill -9`. Full suite green (334 passed).
