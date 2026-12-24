# Waypad

A fast and small text editor for Wayland. Hand-made interface (no GUI
toolkit), quick on large files, and it never loses your work: every
open buffer - including unsaved changes - survives a restart.

![Waypad screenshot](docs/screenshot.png)

## Highlights

- **Persistent buffers**: tabs, unsaved edits, carets, selections,
  scroll positions, the pane layout, the window size - and, where the
  compositor supports it (KWin), the window position - are restored on
  the next launch. Edits are continuously backed up, so even a crash or
  a forced kill keeps your text. Extra windows (File > New Window)
  restore too: Exit (Ctrl+Q) saves and closes every window, and the
  next launch brings them all back. Closing one window (its × or
  File > Close Window) while others stay open drops it from the
  restored set; closing the only window saves it like Exit.
- **Tabs and multiple panes**: split right/down, drag the splitter,
  drag tabs to reorder, move or mirror a tab into the other view,
  reopen closed tabs (Ctrl+Shift+T), close others/all from the tab
  menu.
- **Quick Open (Ctrl+P)**: Sublime-style fuzzy file finder over the
  open folder, open tabs and recent files, using exhaustive
  best-alignment scoring (camel-case, separator, consecutive-match and
  start bonuses); arrows/Page keys navigate, Enter opens, Esc closes.
- **Large files**: files over 64 MB automatically turn off syntax
  highlighting, bracket matching and word wrap; files over 512 MB
  are memory-mapped and stay editable without loading into RAM,
  in every supported encoding (UTF-16, Latin-1, BOM/CRLF files
  present decoded, LF-normalized text through a transcoding
  source).
  Their unsaved edits back up as a small piece journal (the edit
  pieces only, replayed over the file on restart), so inspecting
  — and even editing — a multi-GB log costs no gigabytes of disk.
- **Multi-cursor editing** (Sublime style): Ctrl+D adds the next
  occurrence, Ctrl+click places carets, Ctrl+Alt+Up/Down stacks them,
  Ctrl+Shift+L splits a selection into lines, Ctrl+U removes the last
  one, Esc collapses. Paste distributes clipboard lines across the
  carets and every multi-edit is a single undo step.
- **Column (rectangular) selection**: Alt+drag or middle-drag, then
  type to edit every row.
- **Find and replace**: match case, whole word, multi-line queries,
  match highlighting and counts, **Find in Files** across a folder with
  a clickable results list.
- **Syntax highlighting** for Rust, C/C++, Python, JavaScript/
  TypeScript, JSON, Shell, TOML, Markdown, HTML/XML, CSS, SQL, YAML,
  Go and Java - with a per-tab language override.
- **Language servers (LSP)**: installed servers on PATH are used
  automatically - rust-analyzer, clangd, gopls, pyright-langserver/
  pylsp, typescript-language-server, jdtls, lua-language-server -
  for diagnostics (underlined spans, counts in the status bar),
  hover (rest the pointer on a word, or Edit > Show Hover),
  go-to-definition (F12), and find all references (Shift+F12,
  results in the clickable panel above the find bar). Buffers
  sync live as you type. Toggle with
  View > LSP; `WAYPAD_DISABLE_LSP=1` disables entirely and
  `WAYPAD_LSP_RUST` / `WAYPAD_LSP_GO` / ... override a command line.
  With no server installed for a language, the editor behaves
  exactly as before.
- **Encodings and line endings**: UTF-8, UTF-16 LE/BE and ISO-8859-1,
  BOM preserved, LF/CRLF/CR preserved and convertible, mixed line
  endings detected and offered for conversion.
- **Editing conveniences**: auto-pairing of brackets and quotes,
  grouped undo/redo, smart Home, bookmarks (Ctrl+F2, F2, Shift+F2),
  duplicate/delete/move/join/sort/unique/trim lines, case conversion,
  comment toggling (Ctrl+/), indentation conversion, document
  statistics.
- **Display options**: word wrap, indent guides, whitespace markers,
  line numbers, tab width 2/4/8, zoom, light/dark theme.
- **Desktop integration**: drag-and-drop files onto the window, recent
  files, Save All, Save a Copy, Reload from Disk, clipboard.

## Install and run

```sh
cargo build --release -p waypad
./target/release/waypad            # restores your session
./target/release/waypad file.txt   # plus this file as a tab
./target/release/waypad --no-session   # ephemeral (no state touched)
```

Requires a Wayland compositor and the system libraries `wayland-client`,
`xkbcommon` and a standard 2D graphics stack.

State lives in `~/.config/waypad/` (session) and
`~/.local/share/waypad/` (buffer backups).

## Keyboard shortcuts

| Chord | Action |
| --- | --- |
| Ctrl+N / Ctrl+O | new tab / open file |
| Ctrl+P | quick open file (fuzzy search workspace/open/recent files) |
| Ctrl+S / Ctrl+Shift+S | save / save as |
| Ctrl+W / Ctrl+Shift+T | close tab / reopen closed tab |
| Ctrl+Q | quit |
| Ctrl+Z / Ctrl+Y | undo / redo |
| Ctrl+X / Ctrl+C / Ctrl+V | cut / copy / paste (no selection: whole line) |
| Ctrl+A | select all |
| Ctrl+F / Ctrl+H | find / replace |
| Ctrl+G | go to line |
| Ctrl+Tab / Ctrl+Shift+Tab | next / previous tab |
| F6 / Shift+F6 | next / previous pane |
| Ctrl++ / Ctrl+- / Ctrl+0 | zoom in / out / reset |
| Ctrl+/ | toggle comment |
| Ctrl+B / Shift+Ctrl+B | go to matching bracket / select between brackets |
| F12 / Shift+F12 | go to definition / find all references (LSP) |
| Ctrl+J | join lines |
| Ctrl+D | add next occurrence |
| Ctrl+Shift+D | duplicate line |
| Ctrl+U | remove last added cursor |
| Ctrl+Shift+L | split selection into lines |
| Ctrl+Alt+Up/Down | add cursor above / below |
| Ctrl+K Ctrl+D | skip occurrence |
| Ctrl+K Ctrl+U / Ctrl+K Ctrl+L | uppercase / lowercase |
| Ctrl+K Ctrl+K / Ctrl+K Ctrl+Backspace | delete to line end / start |
| F2 / Shift+F2 / Ctrl+F2 | next / previous / toggle bookmark |
| F5 | insert date and time |
| Alt+F / E / V / T / N / H | open a menu (arrows navigate, Enter activates) |

## Limitations

- No horizontal wheel-only panes: long lines scroll with the wheel or
  keys (Shift+wheel scrolls sideways where the compositor sends it).
- Non-UTF-8 files are limited to UTF-16 and ISO-8859-1; anything else is
  decoded lossily.
- Launching `waypad` again while it is already running opens an
  ephemeral window with its own session namespace; use File > New
  Window for a window that is saved and restored. A crashed
  instance's buffers are recovered by the main instance on its next
  start.
- On compositors without server-side decorations (GNOME) Waypad draws
  its own titlebar; elsewhere the system titlebar is used.
- Window *position* is restored where the compositor supports
  xdg-session-management-v1 (KWin); elsewhere Wayland leaves placement
  to the compositor. Size, maximized state and per-tab scroll/caret are
  always remembered. To pin the window somewhere on a compositor
  without session restore, use a window rule (sway:
  `for_window [app_id="waypad"] move position 100 100`).
