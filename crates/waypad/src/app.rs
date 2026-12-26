//! Application model and drawing for waypad.
//!
//! Runtime model: a list of [`Pane`]s laid out by a
//! [`LayoutNode`] tree. Each pane owns its tabs; each tab holds a
//! `DocId` into the shared [`DocumentStore`] (two views can show one
//! document) plus view state (scroll). The session snapshot in
//! `waypad-core` mirrors this 1:1 for persistence.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use wayland_client::{Connection, QueueHandle};
use waypad_core::buffer::char_len;
use waypad_core::session::{WindowSession, SESSION_VERSION};
use waypad_core::{
    DocId, Document, DocumentStore, EditorSettings, LayoutNode, LineEnding, PaneSession, Pos,
    Session, SidebarState, SplitDir, Store, TabSession, WindowState,
};

use crate::editor::{self, EditEffect, EditorStyle};
use crate::ui::{CursorKind, FieldOutcome, FontKind, MenuDef, MenuItem, Rect, Ui};
use crate::App;

pub const TAB_H: f64 = 30.0;
pub const MENU_H: f64 = 26.0;
pub const TOOLBAR_H: f64 = 30.0;
pub const TITLE_H: f64 = 32.0;
/// Above this size a tab runs in "large file" mode: no syntax
/// highlighting, bracket matching, word wrap or match collection.
pub const LARGE_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Above this size a file is memory-mapped instead of loaded
/// (editable, no copy in RAM); backups are skipped at this size.
pub const HUGE_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// Bytes read for the bounded read-only preview used when a huge file
/// cannot be mapped.
pub const PREVIEW_BYTES: u64 = 8 * 1024 * 1024;
pub const STATUS_H: f64 = 24.0;
pub const SPLIT_GAP: f64 = 8.0;

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------- model

pub struct Tab {
    /// Handle into the App's `DocumentStore` (the single owner).
    pub doc_id: DocId,
    /// Preview tab (Sublime): opened by a single click in the folder
    /// sidebar and reused by the next one; double-click pins it.
    pub transient: bool,
    /// Implicit empty buffer (startup / after the last tab closed):
    /// hidden from the tab strip until it has content, unlike a tab
    /// the user created with Ctrl+N.
    pub placeholder: bool,
    /// Vertical scroll in pixels.
    pub scroll: f64,
    /// Horizontal scroll in pixels.
    pub scroll_x: f64,
    /// Backup file on disk holding unsaved text (dirty buffers).
    pub backup: Option<String>,
    /// Document revision at the last backup write.
    pub backup_rev: u64,
    /// Per-line lexer states for syntax highlighting.
    pub lex: crate::syntax::LexCache,
    /// Per-line visual row counts (word wrap).
    pub wrap: crate::editor::WrapCache,
    /// Syntax override (None = detect from the file name).
    pub lang: Option<crate::syntax::Lang>,
    /// Longest line width (horizontal scrollbar).
    pub width: crate::editor::WidthCache,
    /// Large-file mode (expensive per-frame work disabled).
    pub large: bool,
    /// When the backup file was last (re)written.
    pub last_backup: Option<Instant>,
    /// Mapped view of a large file (read-only preview navigation).
    pub preview: Option<waypad_core::LineView>,
    /// Geometry of the last draw (key scrolling for preview tabs).
    pub line_h: f64,
    pub view_h: f64,
    /// Bookmarked lines (F2 navigation).
    pub bookmarks: std::collections::BTreeSet<usize>,
}

impl Tab {
    pub fn new(doc_id: DocId, backup_rev: u64) -> Self {
        Self {
            doc_id,
            transient: false,
            placeholder: false,
            scroll: 0.0,
            scroll_x: 0.0,
            backup: None,
            backup_rev,
            lex: crate::syntax::LexCache::new(),
            wrap: crate::editor::WrapCache::new(),
            lang: None,
            width: crate::editor::WidthCache::new(),
            large: false,
            last_backup: None,
            preview: None,
            line_h: 0.0,
            view_h: 0.0,
            bookmarks: Default::default(),
        }
    }

    /// This tab's document in the store. Panics if the handle is
    /// dead — that would be an ownership bug (every live tab holds
    /// a reference, so its document cannot have been freed).
    pub fn doc<'a>(&self, docs: &'a DocumentStore) -> &'a Document {
        docs.get(self.doc_id).expect("tab document alive")
    }

    pub fn doc_mut<'a>(&self, docs: &'a mut DocumentStore) -> &'a mut Document {
        docs.get_mut(self.doc_id).expect("tab document alive")
    }
}

pub struct Pane {
    pub tabs: Vec<Tab>,
    pub active: usize,
    /// Horizontal offset of the tab strip when tabs overflow.
    pub tab_scroll: f64,
    // Computed every frame:
    pub rect: Rect,
    pub strip_rect: Rect,
    pub editor_rect: Rect,
}

impl Default for Pane {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            active: 0,
            tab_scroll: 0.0,
            rect: Rect::default(),
            strip_rect: Rect::default(),
            editor_rect: Rect::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SplitterHit {
    /// Path in the layout tree (0 = first child, 1 = second).
    pub path: Vec<usize>,
    pub rect: Rect,
    /// Whole area of the split this handle belongs to.
    pub area: Rect,
    pub dir: SplitDir,
}

#[derive(Default)]
pub struct FindState {
    pub open: bool,
    pub replace: bool,
    pub query: String,
    pub replacement: String,
    pub match_case: bool,
    pub whole_word: bool,
    /// Find in Files mode (directory search with a results pane).
    pub in_files: bool,
    pub dir: String,
    pub hits: Vec<waypad_core::Hit>,
    pub hits_scroll: f64,
}

pub enum Dialog {
    About,
    GoTo {
        text: String,
    },
    /// Ctrl+P quick file palette.
    QuickOpen {
        query: String,
        files: Vec<waypad_core::QuickFile>,
        matches: Vec<usize>,
        filtered_query: String,
        selected: usize,
        scroll: f64,
        root: PathBuf,
    },
    Message {
        title: String,
        text: String,
    },
    ConfirmClose {
        pane: usize,
        tab: usize,
        title: String,
    },
    /// Bulk close: `count` modified tabs would be discarded.
    ConfirmDiscard {
        count: usize,
        keep: Option<(usize, usize)>,
    },
    /// Closing one of several windows would discard its unsaved
    /// changes (they are not restored later): ask first.
    ConfirmCloseWindow {
        count: usize,
    },
    /// Reload from disk would discard unsaved changes.
    ConfirmReload {
        pane: usize,
        tab: usize,
        title: String,
    },
    /// A file was opened with mixed line endings: offer conversion.
    MixedEndings {
        pane: usize,
        tab: usize,
        info: waypad_core::LineEndingInfo,
        target: LineEnding,
    },
    /// In-app file browser (open / save as / save a copy).
    FilePicker {
        picker: waypad_core::filepicker::FilePicker,
        mode: FileMode,
        /// (pane, tab) for the save modes.
        target: Option<(usize, usize)>,
        /// File-name field; also accepts a path.
        name: String,
        list_scroll: f64,
        /// Close the tab after saving (save-and-close flow).
        close_after: bool,
        /// The second press of a double-click that navigated a
        /// directory must not act on the freshly listed row.
        suppress_double: bool,
    },
}

/// What the file picker was opened for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileMode {
    Open,
    /// Choose a directory (the picker's current dir is accepted).
    OpenFolder,
    SaveAs,
    SaveCopy,
}

/// One row of the folder tree.
#[derive(Clone, Debug)]
pub struct SideRow {
    pub path: std::path::PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
}

/// Sublime-style folder sidebar: a lazily expanded directory tree.
#[derive(Default)]
pub struct Sidebar {
    pub root: std::path::PathBuf,
    pub expanded: HashSet<std::path::PathBuf>,
    /// Flattened visible rows (directories first, then files).
    pub rows: Vec<SideRow>,
    pub scroll: f64,
    pub width: f64,
    /// Hidden by "Show Sidebar" while the folder stays remembered.
    pub visible: bool,
}

impl Sidebar {
    pub fn new(root: std::path::PathBuf) -> Self {
        let mut expanded = HashSet::new();
        expanded.insert(root.clone());
        let mut s = Self {
            root,
            expanded,
            rows: Vec::new(),
            scroll: 0.0,
            width: 220.0,
            visible: true,
        };
        s.rebuild();
        s
    }

    /// Walk the tree, listing the children of every expanded dir.
    pub fn rebuild(&mut self) {
        self.rows.clear();
        let root = self.root.clone();
        self.walk(&root, 0);
    }

    fn walk(&mut self, dir: &std::path::Path, depth: usize) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| {
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            (!is_dir, e.file_name().to_string_lossy().to_lowercase())
        });
        for e in entries {
            let path = e.path();
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let name = e.file_name().to_string_lossy().into_owned();
            self.rows.push(SideRow {
                path: path.clone(),
                name,
                depth,
                is_dir,
            });
            if is_dir && self.expanded.contains(&path) {
                self.walk(&path, depth + 1);
            }
        }
    }

    /// Expand or collapse a directory row.
    pub fn toggle(&mut self, path: &std::path::Path) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_path_buf());
        }
        self.rebuild();
    }
}

/// Rebuild a sidebar from its persisted state. A root that no
/// longer exists (or is not a directory) restores as no sidebar.
fn sidebar_from_state(st: &SidebarState) -> Option<Sidebar> {
    let root = PathBuf::from(&st.root);
    if !root.is_dir() {
        return None;
    }
    let mut sb = Sidebar::new(root);
    sb.expanded = st
        .expanded
        .iter()
        .map(PathBuf::from)
        .collect::<HashSet<_>>();
    sb.expanded.insert(sb.root.clone());
    sb.rebuild();
    sb.scroll = st.scroll.max(0.0);
    sb.width = if st.width.is_finite() && st.width >= 120.0 && st.width <= 4000.0 {
        st.width
    } else {
        220.0
    };
    sb.visible = st.visible;
    Some(sb)
}

fn sidebar_to_state(sb: &Sidebar) -> SidebarState {
    SidebarState {
        root: sb.root.to_string_lossy().into_owned(),
        expanded: sb
            .expanded
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect(),
        scroll: sb.scroll,
        width: sb.width,
        visible: sb.visible,
    }
}

/// Floating right-click menu over the editor.
pub struct CtxMenu {
    pub x: f64,
    pub y: f64,
    pub items: Vec<CtxItem>,
}

pub enum CtxItem {
    Sep,
    Act {
        label: &'static str,
        action: Action,
        enabled: bool,
    },
}

impl CtxItem {
    fn act(label: &'static str, action: Action, enabled: bool) -> Self {
        CtxItem::Act {
            label,
            action,
            enabled,
        }
    }
}

fn ctx_items(tab: &Tab, docs: &DocumentStore) -> Vec<CtxItem> {
    let has_sel = tab.doc(&docs).selection_range().is_some();
    vec![
        CtxItem::act("Undo", Action::Undo, tab.doc(&docs).can_undo()),
        CtxItem::act("Redo", Action::Redo, tab.doc(&docs).can_redo()),
        CtxItem::Sep,
        CtxItem::act("Cut", Action::Cut, has_sel),
        CtxItem::act("Copy", Action::Copy, has_sel),
        CtxItem::act("Paste", Action::Paste, true),
        CtxItem::act("Select All", Action::SelectAll, true),
        CtxItem::Sep,
        CtxItem::act("Duplicate Line", Action::DuplicateLine, true),
        CtxItem::act("Delete Line", Action::DeleteLine, true),
        CtxItem::Sep,
        CtxItem::act("Go to Definition", Action::GotoDefinition, true),
        CtxItem::act("Find All References", Action::FindReferences, true),
        CtxItem::act("Show Hover", Action::ShowHover, true),
        CtxItem::act("Find...", Action::Find, true),
    ]
}

enum DialogAction {
    None,
    Close,
    GoTo(String),
    SaveClose(usize, usize),
    DiscardClose(usize, usize),
    SaveCloseWindow,
    DiscardCloseWindow,
    DiscardBulk(Option<(usize, usize)>),
    Reload(usize, usize),
    ConvertEndings(usize, usize, LineEnding),
    /// A file was chosen in the picker.
    FileChosen {
        path: std::path::PathBuf,
        mode: FileMode,
        target: Option<(usize, usize)>,
        close_after: bool,
    },
}

#[derive(Clone, Debug)]
pub enum Action {
    NewTabIn(usize),
    NewWindow,
    CloseWindow,
    Open,
    OpenFolder,
    QuickOpen,
    ToggleSidebar,
    OpenPath(std::path::PathBuf),
    Save,
    SaveAs,
    CloseTabAt(usize, usize),
    CloseActiveTab,
    Quit,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
    Find,
    Replace,
    FindNext,
    FindPrev,
    ReplaceOne,
    ReplaceAll,
    ReplaceAllDocs,
    RunFindInFiles,
    OpenHit(usize),
    CloseFind,
    Goto,
    SplitRow,
    SplitColumn,
    ClosePane,
    MoveTabOther,
    MirrorToOtherView,
    NextTab,
    PrevTab,
    ToggleLineNumbers,
    ToggleTheme,
    ZoomIn,
    ZoomOut,
    ResetZoom,
    SidebarFontIn,
    SidebarFontOut,
    SidebarFontReset,
    ToggleWordWrap,
    ToggleIndentGuides,
    ToggleWhitespace,
    SetTabWidth(usize),
    About,
    ActivateTab(usize, usize),
    ReorderTab(usize, usize, usize),
    OpenRecent(usize),
    Reload,
    SaveAll,
    SaveCopy,
    DocStats,
    NextPane,
    PrevPane,
    ReopenClosedTab,
    CloseOthers(usize, usize),
    CloseAllTabs,
    MoveTabFrom(usize, usize),
    MirrorTabAt(usize, usize),
    CopyPath(usize, usize),
    SetLanguage(Option<crate::syntax::Lang>),
    ToggleComment,
    GotoBracket,
    JoinLines,
    RemoveEmptyLines,
    RemoveDuplicateLines,
    SortAsc,
    SortDesc,
    TrimWhitespace,
    IndentToTabs,
    IndentToSpaces,
    InsertDateTime,
    NextOccurrence,
    ToggleBookmark,
    NextBookmark,
    PrevBookmark,
    DuplicateLine,
    DeleteLine,
    MoveLineUp,
    MoveLineDown,
    UpperCase,
    LowerCase,
    SetEncoding(waypad_core::Encoding),
    SetLineEnding(LineEnding),
    ToggleLsp,
    GotoDefinition,
    ShowHover,
    FindReferences,
}

struct FrameCtx<'a> {
    actions: &'a mut Vec<Action>,
    selecting: &'a mut Option<(usize, usize)>,
    pending_ensure: &'a mut bool,
    sb_drag: &'a mut Option<(usize, usize, bool, f64)>,
    ctx_menu: &'a mut Option<CtxMenu>,
    press_double: bool,
    shift: bool,
    ctrl: bool,
    alt: bool,
    left_down: bool,
    middle_down: bool,
    column: &'a mut Option<(Pos, Pos)>,
    tab_drag: &'a mut Option<(usize, usize, f64)>,
    hint: &'a mut Option<(String, Rect)>,
    blink: bool,
    active_pane: usize,
    modal: bool,
    multi_pane: bool,
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn fresh_id() -> String {
    let n = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("buf-{:x}-{n}", now_nanos())
}

/// Local date/time stamp ("YYYY-MM-DD HH:MM:SS").
fn local_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn le_str(le: LineEnding) -> &'static str {
    match le {
        LineEnding::Lf => "lf",
        LineEnding::Crlf => "crlf",
        LineEnding::Cr => "cr",
    }
}

fn parse_le(s: &str) -> LineEnding {
    match s {
        "crlf" => LineEnding::Crlf,
        "cr" => LineEnding::Cr,
        _ => LineEnding::Lf,
    }
}

/// Absolute form of a document path (LSP URIs must be absolute;
/// CLI-opened relative paths are made absolute against the cwd).
fn abs_path(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    }
}

fn doc_uri(doc: &Document) -> Option<String> {
    doc.path
        .as_deref()
        .map(|p| waypad_core::lsp::path_to_uri(&abs_path(p)))
}

/// One line (0-based) of a file, streamed (for reference results in
/// files that are not open). Long lines are truncated for display.
fn file_line(path: &Path, want: usize) -> Option<String> {
    use std::io::BufRead as _;
    let f = std::fs::File::open(path).ok()?;
    for (i, line) in std::io::BufReader::new(f).lines().enumerate() {
        if i == want {
            let line = line.ok()?;
            return Some(line.chars().take(4096).collect());
        }
    }
    None
}

// ---------------------------------------------------------------- startup

impl App {
    pub fn new(store: Store, restore: bool, persist: bool, files: &[PathBuf]) -> Self {
        // One instance owns the base session state. A second
        // concurrent instance restores a read-only snapshot of it but
        // persists under its own per-PID namespace, so neither can
        // clobber the other.
        let base = store.clone();
        // --no-session is ephemeral: never hold the flock that grants
        // other instances permission to persist the shared session.
        let lock = if persist { store.acquire_lock() } else { None };
        let (store, persist_enabled, session, adopted_slot, pending_window_spawns) = if !persist {
            (store, false, None, None, Vec::new())
        } else if lock.is_some() {
            let mut session = if restore { store.load_session() } else { None };
            let mut adopted_slot = None;
            let mut pending_window_spawns = Vec::new();
            if restore {
                // Extra windows live in slot files. Ones with a live
                // pid are already on screen; the launcher spawns a
                // process for each remaining one (see `main`).
                let mut dead: Vec<WindowState> = store
                    .load_window_states()
                    .into_iter()
                    .filter(|w| !store.window_alive(&w.id))
                    .collect();
                if session.is_none() && !dead.is_empty() {
                    // No primary session saved: adopt the first
                    // saved window as the primary one.
                    let first = dead.remove(0);
                    adopted_slot = Some(first.id.clone());
                    session = Some(first.to_session());
                }
                pending_window_spawns = dead.iter().map(|w| w.id.clone()).collect();
            }
            (store, true, session, adopted_slot, pending_window_spawns)
        } else {
            eprintln!("waypad: another instance owns the session; using a per-instance session");
            let mut session = if restore { base.load_session() } else { None };
            // A second CLI instance starts without the folder
            // sidebar (restored windows keep theirs).
            if let Some(s) = &mut session {
                s.sidebar = None;
            }
            (
                base.instance(std::process::id()),
                true,
                session,
                None,
                Vec::new(),
            )
        };
        Self::build(
            store,
            persist_enabled,
            lock,
            session,
            None,
            adopted_slot,
            pending_window_spawns,
            files,
        )
    }

    /// A window restored from its slot file (`--window <id>`): an
    /// extra window process in a multi-window launch. It shares the
    /// base store (and backup dir) with the primary window but
    /// persists only its own slot file, and never takes the session
    /// flock or runs orphan recovery. Its compositor session id comes
    /// from (and is saved back to) its own slot.
    pub fn new_for_window(store: Store, window_id: &str, persist: bool, files: &[PathBuf]) -> Self {
        let state = store
            .load_window_state(window_id)
            .unwrap_or_else(|| WindowState::new(window_id));
        let session = state.to_session();
        let mut app = Self::build(
            store,
            persist,
            None,
            Some(session),
            Some(window_id.to_string()),
            None,
            Vec::new(),
            files,
        );
        if persist {
            // Make the slot durable right away: a window that is
            // never edited must still restore on the next launch.
            app.save_window_slot();
        }
        app
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        store: Store,
        persist_enabled: bool,
        lock: Option<std::fs::File>,
        session: Option<Session>,
        window_id: Option<String>,
        adopted_slot: Option<String>,
        pending_window_spawns: Vec<String>,
        files: &[PathBuf],
    ) -> Self {
        let mut panes: Vec<Pane> = Vec::new();
        let mut layout = LayoutNode::Leaf { pane: 0 };
        let mut settings = EditorSettings::default();
        let mut untitled_counter = 0usize;
        let mut normal_size = (1100u32, 760u32);
        let mut maximized = false;
        let mut session_id = None;
        let mut active_pane = 0usize;
        let mut referenced: HashSet<String> = HashSet::new();
        let mut recent_files: Vec<String> = Vec::new();
        let mut sidebar: Option<Sidebar> = None;
        let mut docs = DocumentStore::new();
        // Mirrored tabs share one document id in the snapshot; the
        // second view re-acquires it instead of reopening the file.
        let mut shared_docs: HashMap<String, DocId> = HashMap::new();
        if let Some(s) = &session {
            sidebar = s.sidebar.as_ref().and_then(sidebar_from_state);
            settings = s.settings.clone();
            untitled_counter = s.untitled_counter;
            normal_size = (s.window.width.max(320), s.window.height.max(240));
            maximized = s.window.maximized;
            session_id = s.window.session_id.clone();
            active_pane = s.active_pane;
            layout = s.layout.clone();
            recent_files = s.recent_files.clone();
            for ps in &s.panes {
                let mut pane = Pane::default();
                for ts in &ps.tabs {
                    if let Some(b) = &ts.backup {
                        referenced.insert(b.clone());
                    }
                    pane.tabs
                        .push(restore_tab(&mut docs, &store, ts, &mut shared_docs));
                }
                pane.active = ps.active.min(pane.tabs.len().saturating_sub(1));
                panes.push(pane);
            }
        }
        if panes.is_empty() {
            panes.push(Pane::default());
        }
        let mut app = App {
            running: true,
            quitting: false,
            compositor: None,
            shm: None,
            wm_base: None,
            surface: None,
            xdg_surface: None,
            toplevel: None,
            decoration_manager: None,
            toplevel_decoration: None,
            seat: None,
            keyboard: None,
            keyboard_proxy: None,
            pointer_proxy: None,
            data_manager: None,
            data_device: None,
            data_source: None,
            clipboard_text: String::new(),
            own_clipboard: false,
            data_offer: None,
            pending_offer: None,
            expect_own_offer: false,
            serial: 0,
            cursor_shape_manager: None,
            cursor_devices: Vec::new(),
            cursor_theme: None,
            cursor_surface: None,
            cursor_shape: None,
            last_enter_serial: 0,
            scale: 1,
            applied_scale: 0,
            output_scales: std::collections::HashMap::new(),
            entered_outputs: std::collections::HashSet::new(),
            size: normal_size,
            configured: false,
            pool: None,
            next_pool_gen: 0,
            pending_redraw: false,
            dirty: true,
            last_title: String::new(),
            maximize_pending: maximized,
            toplevel_maximized: false,
            session_manager: None,
            session: None,
            toplevel_session: None,
            session_adopt: false,
            session_id,
            ui: crate::ui::UiState::new(),
            panes,
            layout,
            active_pane,
            sidebar,
            sidebar_rect: None,
            sidebar_dragging: false,
            settings,
            untitled_counter,
            splitters: Vec::new(),
            dragging_split: None,
            find: FindState::default(),
            dialog: None,
            status_msg: None,
            store,
            docs,
            session_dirty: false,
            backup_due: false,
            last_autosave: Instant::now(),
            left_down: false,
            last_click: None,
            blink_visible: true,
            blink_last: Instant::now(),
            activated: true,
            blink_only: false,
            front_idx: None,
            buf_valid: [false, false],
            caret_snap: None,
            repeat: None,
            normal_size,
            shift_down: false,
            ctrl_down: false,
            press_double: false,
            selecting: None,
            pending_ensure: false,
            conn_stored: None,
            qh_stored: None,
            chord: None,
            alt_down: false,
            middle_down: false,
            column_drag: None,
            csd_active: false,
            tab_drag: None,
            session_lock: lock,
            persist_enabled,
            window_id,
            adopted_slot,
            quit_all: false,
            close_discards_state: false,
            pending_close_window_save: false,
            pending_window_spawns,
            slot_children: Vec::new(),
            sb_drag: None,
            ctx_menu: None,
            recent_files,
            closed_tabs: Vec::new(),
            closed_cap: 20,
            find_matches: Vec::new(),
            find_cache_key: None,
            lsp: crate::lsp_client::LspHub::new(),
            lsp_hover: None,
            lsp_dwell: None,
            lsp_dwell_pos: None,
            drop_offer: None,
            drop_mimes: Vec::new(),
            pending_source_actions: None,
            drop_source_actions: None,
            drop_action: None,
            discard_compositor_session: false,
        };
        app.active_pane = app.active_pane.min(app.panes.len() - 1);
        for pane in &mut app.panes {
            for tab in &mut pane.tabs {
                let len = tab
                    .doc(&app.docs)
                    .path
                    .as_ref()
                    .and_then(|p| std::fs::metadata(p).ok())
                    .map(|md| md.len())
                    .unwrap_or(0);
                tab.large = tab.large || len > LARGE_FILE_BYTES || tab.doc(&app.docs).readonly;
                if tab.doc(&app.docs).readonly {
                    tab.preview = tab
                        .doc(&app.docs)
                        .path
                        .as_deref()
                        .and_then(|p| waypad_core::LineView::open(p, 1).ok());
                }
            }
        }
        // Only the lock owner may reclaim leftovers (base or dead
        // instances); a second instance never touches them. Backups
        // referenced by extra-window slot files are live state, not
        // orphans.
        if app.session_lock.is_some() {
            let mut referenced = referenced;
            referenced.extend(slot_referenced_backups(&app.store));
            app.recover_orphans(referenced);
        }
        // Every pane needs at least one tab to be usable.
        for i in 0..app.panes.len() {
            if app.panes[i].tabs.is_empty() {
                app.new_placeholder_in(i);
            }
        }
        app.active_pane = active_pane.min(app.panes.len() - 1);
        for f in files {
            app.open_path(f);
        }
        app
    }

    fn recover_orphans(&mut self, referenced: HashSet<String>) {
        let mut recovered = self.store.recover_orphans(&referenced).unwrap_or_default();
        // Crashed second instances left their own namespaces behind.
        recovered.extend(self.store.recover_dead_instances());
        if !recovered.is_empty() {
            self.session_dirty = true;
        }
        let mut consumed_pids: HashSet<u32> = HashSet::new();
        let mut failed_pids: HashSet<u32> = HashSet::new();
        for r in &recovered {
            let ok = self.restore_recovered(r);
            if let Some(pid) = r.origin_pid {
                if ok && self.store.remove_dead_backup(pid, &r.name).is_ok() {
                    consumed_pids.insert(pid);
                } else {
                    failed_pids.insert(pid);
                }
            }
        }
        for pid in consumed_pids {
            if !failed_pids.contains(&pid) {
                let _ = self.store.cleanup_dead_instance(pid);
            }
        }
    }

    /// Turn one recovered backup into a tab. Returns false when the
    /// data could not be restored (so a dead namespace with this
    /// backup must be kept for a later attempt).
    fn restore_recovered(&mut self, r: &waypad_core::persist::Recovered) -> bool {
        let base = r.name.trim_end_matches(".bak").to_string();
        let collision = self
            .panes
            .iter()
            .flat_map(|p| p.tabs.iter())
            .any(|t| t.doc(&self.docs).id == base);
        let id = if collision { fresh_id() } else { base };
        let ts = r.tab.as_ref();
        let path = ts
            .and_then(|t| t.path.clone())
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let mut doc = if r.data.starts_with(waypad_core::piece_table::JOURNAL_MAGIC) {
            // A journal is only meaningful replayed over the file
            // it was taken against (checked by apply_journal).
            let Some(p) = path.filter(|p| p.exists()) else {
                return false;
            };
            let Ok(mut d) = Document::open_mapped(id.clone(), &p) else {
                return false;
            };
            if !d.apply_journal(&r.data) {
                return false;
            }
            d
        } else {
            let Ok(text) = String::from_utf8(r.data.clone()) else {
                return false;
            };
            Document::from_text(id.clone(), &text, path)
        };
        if let Some(t) = ts {
            doc.line_ending = parse_le(&t.line_ending);
            doc.encoding = waypad_core::Encoding::from_key(&t.encoding);
            doc.bom = t.bom;
            doc.untitled_title = if t.title.is_empty() {
                "recovered".to_string()
            } else {
                t.title.clone()
            };
        } else {
            doc.untitled_title = "recovered".to_string();
        }
        doc.dirty = true;
        let rev = doc.revision;
        let base_name = Store::backup_name(&id);
        let need_copy = r.origin_pid.is_some() || r.name != base_name;
        let (backup, backup_rev) = if need_copy {
            // Make the recovered data durable in the base backup dir
            // before dropping a dead namespace's copy.
            let res = self
                .store
                .write_backup_with(&id, |f| std::io::Write::write_all(f, &r.data));
            match res {
                Ok(name) => (Some(name), rev),
                Err(_) => return false,
            }
        } else {
            (Some(r.name.clone()), 0)
        };
        if collision && r.origin_pid.is_none() {
            // Base orphan colliding with a live buffer's id: its old
            // unreferenced backup is superseded by the fresh-id copy.
            let _ = self.store.remove_backup(&r.name);
        }
        let doc_id = self.docs.add(doc);
        let tab = Tab {
            doc_id,
            transient: false,
            placeholder: false,
            scroll: 0.0,
            scroll_x: 0.0,
            backup,
            backup_rev,
            lex: crate::syntax::LexCache::new(),
            wrap: crate::editor::WrapCache::new(),
            lang: None,
            width: crate::editor::WidthCache::new(),
            large: false,
            last_backup: None,
            preview: None,
            line_h: 0.0,
            view_h: 0.0,
            bookmarks: Default::default(),
        };
        self.panes[0].tabs.push(tab);
        self.panes[0].active = self.panes[0].tabs.len() - 1;
        true
    }

    // ---- active document ----

    /// Document of any tab, by pane and tab index. This is the single
    /// access point a shared-document store (DocId) would resolve.
    pub fn tab_doc(&self, pane: usize, tab: usize) -> Option<&Document> {
        let id = self.panes.get(pane)?.tabs.get(tab)?.doc_id;
        self.docs.get(id)
    }

    pub fn tab_doc_mut(&mut self, pane: usize, tab: usize) -> Option<&mut Document> {
        let id = self.panes.get(pane)?.tabs.get(tab)?.doc_id;
        self.docs.get_mut(id)
    }

    pub fn active_doc(&self) -> Option<&Document> {
        let tab = self.panes.get(self.active_pane)?.active;
        self.tab_doc(self.active_pane, tab)
    }

    pub fn active_doc_mut(&mut self) -> Option<&mut Document> {
        let tab = self.panes.get(self.active_pane)?.active;
        self.tab_doc_mut(self.active_pane, tab)
    }

    // ---- tab / pane operations ----

    /// An implicit empty buffer: shown without a tab until used.
    fn new_placeholder_in(&mut self, pane_idx: usize) {
        self.new_tab_in(pane_idx);
        if let Some(tab) = self.panes.get_mut(pane_idx).and_then(|p| p.tabs.last_mut()) {
            tab.placeholder = true;
        }
    }

    pub fn new_tab_in(&mut self, pane_idx: usize) {
        let Some(pane) = self.panes.get(pane_idx) else {
            return;
        };
        let _ = pane;
        self.untitled_counter += 1;
        let id = fresh_id();
        // Sublime names new buffers just "untitled" (no counter).
        let title = "untitled".to_string();
        let doc = Document::new_untitled(id, title);
        let rev = doc.revision;
        let doc_id = self.docs.add(doc);
        let pane = &mut self.panes[pane_idx];
        pane.tabs.push(Tab::new(doc_id, rev));
        pane.active = pane.tabs.len() - 1;
        self.active_pane = pane_idx;
        self.pending_ensure = true;
        self.session_dirty = true;
    }

    pub(crate) fn open_path(&mut self, path: &Path) {
        self.open_path_as(path, false);
    }

    /// `transient` opens a preview tab: the next transient open
    /// reuses it instead of piling up tabs; a permanent open (or a
    /// double-click) pins it. A dirty preview is never discarded.
    pub(crate) fn open_path_as(&mut self, path: &Path, transient: bool) {
        // Above HUGE_FILE_BYTES the file is mapped rather than
        // loaded (editable, constant-ish RAM; non-plain-UTF-8
        // encodings map through a transcoding source); the
        // bounded read-only preview is only a fallback if the
        // mapped open itself fails.
        let file_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let huge = file_len > HUGE_FILE_BYTES;
        let large = file_len > LARGE_FILE_BYTES;
        // Focus an existing tab for the same file instead of a duplicate.
        let canon = std::fs::canonicalize(path).ok();
        for (pi, pane) in self.panes.iter().enumerate() {
            for (ti, tab) in pane.tabs.iter().enumerate() {
                let same = match (&tab.doc(&self.docs).path, &canon) {
                    (Some(a), Some(b)) => std::fs::canonicalize(a).ok().as_ref() == Some(b),
                    (Some(a), None) => a == path,
                    _ => false,
                };
                if same {
                    if !transient {
                        // A deliberate open pins a preview tab.
                        self.panes[pi].tabs[ti].transient = false;
                    }
                    self.active_pane = pi;
                    self.panes[pi].active = ti;
                    self.pending_ensure = true;
                    return;
                }
            }
        }
        if transient {
            let pi = self.active_pane;
            if let Some(ti) = self
                .panes
                .get(pi)
                .and_then(|p| p.tabs.iter().position(|t| t.transient))
            {
                let doc_id = self.panes[pi].tabs[ti].doc_id;
                let dirty = self.docs.get(doc_id).map(|d| d.dirty).unwrap_or(false);
                if !dirty {
                    let t = self.panes[pi].tabs.remove(ti);
                    self.docs.release(t.doc_id);
                    let pane = &mut self.panes[pi];
                    if ti < pane.active {
                        pane.active -= 1;
                    }
                    if pane.active >= pane.tabs.len() {
                        pane.active = pane.tabs.len().saturating_sub(1);
                    }
                }
            }
        }
        let id = fresh_id();
        let opened = if huge {
            Document::open_mapped(id.clone(), path)
                .or_else(|_| Document::open_preview(id, path, PREVIEW_BYTES))
        } else {
            Document::open(id, path)
        };
        match opened {
            Ok(doc) => {
                let read_only = doc.readonly;
                let mixed = doc.mixed_endings;
                let rev = doc.revision;
                // A pristine untitled buffer is placeholder clutter:
                // opening a file replaces it (as Sublime does). Kept
                // when it has text, edits or a preview marker.
                let pi = self.active_pane;
                let pristine: Vec<usize> = self.panes[pi]
                    .tabs
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| {
                        t.placeholder
                            && !t.transient
                            && self.docs.get(t.doc_id).is_some_and(|d| {
                                d.path.is_none() && !d.dirty && d.buffer.is_empty()
                            })
                    })
                    .map(|(i, _)| i)
                    .collect();
                for i in pristine.into_iter().rev() {
                    let t = self.panes[pi].tabs.remove(i);
                    self.docs.release(t.doc_id);
                    let pane = &mut self.panes[pi];
                    if pane.active > i {
                        pane.active -= 1;
                    } else if pane.active == i {
                        pane.active = pane.active.saturating_sub(1);
                    }
                }
                let doc_id = self.docs.add(doc);
                let pane_idx = self.active_pane;
                let pane = &mut self.panes[pane_idx];
                pane.tabs.push(Tab::new(doc_id, rev));
                let last = pane.tabs.len() - 1;
                pane.tabs[last].transient = transient;
                pane.tabs[last].large = large || read_only;
                if read_only {
                    pane.tabs[last].preview = waypad_core::LineView::open(path, 1).ok();
                }
                pane.active = last;
                // Offer conversion only for normal-sized, editable
                // files: prompting a huge file is noise.
                if let Some(info) = mixed {
                    if !large && !read_only {
                        self.dialog = Some(Dialog::MixedEndings {
                            pane: pane_idx,
                            tab: last,
                            info,
                            target: info.dominant(),
                        });
                    }
                }
                self.pending_ensure = true;
                self.session_dirty = true;
                self.note_recent(path);
                if read_only {
                    let preview_info = waypad_core::probe_file(path).ok();
                    self.status_msg = Some(match preview_info {
                        Some(p) => format!(
                            "Large file: read-only preview - {} lines, {} MB",
                            p.lines,
                            p.len / (1024 * 1024)
                        ),
                        None => format!(
                            "Large file: read-only preview (first {} MB)",
                            PREVIEW_BYTES / (1024 * 1024)
                        ),
                    });
                }
            }
            Err(e) => {
                self.dialog = Some(Dialog::Message {
                    title: "Cannot open file".into(),
                    text: format!("{}: {e}", path.display()),
                });
            }
        }
    }

    fn note_recent(&mut self, path: &Path) {
        let s = path.to_string_lossy().into_owned();
        self.recent_files.retain(|p| p != &s);
        self.recent_files.insert(0, s);
        self.recent_files.truncate(20);
        self.session_dirty = true;
    }

    /// Directory the picker starts in: the active file's, else the
    /// most recent file's, else the home directory.
    fn picker_start_dir(&self) -> std::path::PathBuf {
        self.active_doc()
            .and_then(|d| d.path.as_ref())
            .and_then(|p| p.parent().map(|x| x.to_path_buf()))
            .or_else(|| {
                self.recent_files
                    .first()
                    .and_then(|p| std::path::Path::new(p).parent().map(|x| x.to_path_buf()))
            })
            .filter(|d| d.is_dir())
            .or_else(waypad_core::filepicker::home_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("/"))
    }

    fn open_folder_dialog(&mut self) {
        let mut picker = waypad_core::filepicker::FilePicker::new(self.picker_start_dir());
        picker.selected = None;
        self.dialog = Some(Dialog::FilePicker {
            picker,
            mode: FileMode::OpenFolder,
            target: None,
            name: String::new(),
            list_scroll: 0.0,
            close_after: false,
            suppress_double: false,
        });
    }

    fn open_files_dialog(&mut self) {
        let picker = waypad_core::filepicker::FilePicker::new(self.picker_start_dir());
        self.dialog = Some(Dialog::FilePicker {
            picker,
            mode: FileMode::Open,
            target: None,
            name: String::new(),
            list_scroll: 0.0,
            close_after: false,
            suppress_double: false,
        });
        self.ui.focus_field("fp_name", 0, true);
    }

    /// Open the picker for a save mode on tab `tab_idx` of pane `pane`.
    fn open_save_dialog(&mut self, pane: usize, tab_idx: usize, mode: FileMode) {
        let Some(doc) = self.tab_doc(pane, tab_idx) else {
            return;
        };
        let name = doc.title();
        let dir = doc
            .path
            .as_ref()
            .and_then(|p| p.parent().map(|x| x.to_path_buf()))
            .filter(|d| d.is_dir())
            .or_else(waypad_core::filepicker::home_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("/"));
        let picker = waypad_core::filepicker::FilePicker::new(dir);
        // `focus_field` places a byte cursor: pass the byte length.
        let len = name.len();
        self.dialog = Some(Dialog::FilePicker {
            picker,
            mode,
            target: Some((pane, tab_idx)),
            name,
            list_scroll: 0.0,
            close_after: false,
            suppress_double: false,
        });
        self.ui.focus_field("fp_name", len, true);
    }

    /// Save a tab; returns true on success.
    fn save_tab(&mut self, pane_idx: usize, tab_idx: usize) -> bool {
        let Some(tab) = self.panes.get(pane_idx).and_then(|p| p.tabs.get(tab_idx)) else {
            return false;
        };
        if tab.doc(&self.docs).readonly {
            self.dialog = Some(Dialog::Message {
                title: "Read-only preview".into(),
                text: "This is a bounded preview of a large file; saving would\ntruncate it. Open the file in a streaming tool to edit it."
                    .into(),
            });
            return false;
        }
        if tab.doc(&self.docs).path.is_none() {
            return self.save_as_tab(pane_idx, tab_idx);
        }
        let path = tab.doc(&self.docs).path.clone().unwrap();
        // Document access goes through the migration accessor.
        let res = match self.tab_doc_mut(pane_idx, tab_idx) {
            Some(doc) => Some(doc.save()),
            None => None,
        };
        match res {
            Some(Ok(())) => {
                let mut backup = None;
                let mut rev = 0;
                if let Some(tab) = self
                    .panes
                    .get_mut(pane_idx)
                    .and_then(|p| p.tabs.get_mut(tab_idx))
                {
                    backup = tab.backup.take();
                    rev = tab.doc(&self.docs).revision;
                    tab.backup_rev = rev;
                }
                if let Some(b) = backup {
                    let _ = self.store.remove_backup(&b);
                }
                self.lsp_send_save(&path);
                self.status_msg = Some(format!("Saved {}", path.display()));
                self.session_dirty = true;
                self.note_recent(&path);
                true
            }
            Some(Err(e)) => {
                self.dialog = Some(Dialog::Message {
                    title: "Cannot save file".into(),
                    text: format!("{}: {e}", path.display()),
                });
                false
            }
            None => false,
        }
    }

    fn save_as_tab(&mut self, pane_idx: usize, tab_idx: usize) -> bool {
        let Some(tab) = self.panes.get(pane_idx).and_then(|p| p.tabs.get(tab_idx)) else {
            return false;
        };
        if tab.doc(&self.docs).readonly {
            self.dialog = Some(Dialog::Message {
                title: "Read-only preview".into(),
                text: "This is a bounded preview of a large file; it cannot be saved.".into(),
            });
            return false;
        }
        self.open_save_dialog(pane_idx, tab_idx, FileMode::SaveAs);
        false
    }

    /// Complete a save-as: write tab `tab_idx` of pane `pane_idx` to
    /// `path` (the picker's accept path).
    fn save_tab_to(&mut self, pane_idx: usize, tab_idx: usize, path: &std::path::Path) -> bool {
        let res = match self.tab_doc_mut(pane_idx, tab_idx) {
            Some(doc) => Some(doc.save_as(path)),
            None => None,
        };
        match res {
            Some(Ok(())) => {
                let mut backup = None;
                if let Some(tab) = self
                    .panes
                    .get_mut(pane_idx)
                    .and_then(|p| p.tabs.get_mut(tab_idx))
                {
                    backup = tab.backup.take();
                    tab.backup_rev = tab.doc(&self.docs).revision;
                }
                if let Some(b) = backup {
                    let _ = self.store.remove_backup(&b);
                }
                self.lsp_send_save(path);
                self.status_msg = Some(format!("Saved {}", path.display()));
                self.session_dirty = true;
                self.note_recent(path);
                true
            }
            Some(Err(e)) => {
                self.dialog = Some(Dialog::Message {
                    title: "Cannot save file".into(),
                    text: format!("{}: {e}", path.display()),
                });
                false
            }
            None => false,
        }
    }

    /// Complete a file picked in the in-app browser (open or save).
    fn complete_file_choice(
        &mut self,
        path: std::path::PathBuf,
        mode: FileMode,
        target: Option<(usize, usize)>,
        close_after: bool,
    ) {
        // Choosing a file consumes the picker (the draw handler
        // normally takes it first; direct calls clear it here).
        if matches!(self.dialog, Some(Dialog::FilePicker { .. })) {
            self.dialog = None;
        }
        match mode {
            FileMode::Open => self.open_path(&path),
            FileMode::OpenFolder => {
                if path.is_dir() {
                    self.sidebar = Some(Sidebar::new(path));
                    self.session_dirty = true;
                }
            }
            FileMode::SaveAs => {
                if let Some((p, t)) = target {
                    if self.save_tab_to(p, t, &path) && close_after {
                        self.close_tab_now(p, t);
                    }
                }
            }
            FileMode::SaveCopy => {
                if let Some(doc) = target.and_then(|(p, t)| self.tab_doc_mut(p, t)) {
                    match doc.save_to(&path) {
                        Ok(()) => self.status_msg = Some(format!("Copied to {}", path.display())),
                        Err(e) => {
                            self.dialog = Some(Dialog::Message {
                                title: "Cannot save copy".into(),
                                text: format!("{}: {e}", path.display()),
                            });
                        }
                    }
                }
            }
        }
        // A Save-As picker from "Save & Close Window" completion:
        // resume the close walk (next untitled tab, or close).
        if self.pending_close_window_save && self.dialog.is_none() {
            self.save_all_and_close_window();
        }
    }

    /// True when another live tab shows the same document (a mirror
    /// view): closing this tab then closes only the view, not the
    /// document, so no save prompt and no backup deletion.
    fn doc_shared_elsewhere(&self, pane_idx: usize, tab_idx: usize) -> bool {
        let Some(doc_id) = self
            .panes
            .get(pane_idx)
            .and_then(|p| p.tabs.get(tab_idx))
            .map(|t| t.doc_id)
        else {
            return false;
        };
        self.panes.iter().enumerate().any(|(pi, p)| {
            p.tabs
                .iter()
                .enumerate()
                .any(|(ti, t)| t.doc_id == doc_id && (pi != pane_idx || ti != tab_idx))
        })
    }

    fn request_close_tab(&mut self, pane_idx: usize, tab_idx: usize) {
        let Some(tab) = self.panes.get(pane_idx).and_then(|p| p.tabs.get(tab_idx)) else {
            return;
        };
        if tab.doc(&self.docs).dirty && !self.doc_shared_elsewhere(pane_idx, tab_idx) {
            self.dialog = Some(Dialog::ConfirmClose {
                pane: pane_idx,
                tab: tab_idx,
                title: tab.doc(&self.docs).title(),
            });
        } else {
            self.close_tab_now(pane_idx, tab_idx);
        }
    }

    fn close_tab_now(&mut self, pane_idx: usize, tab_idx: usize) {
        if pane_idx >= self.panes.len() || tab_idx >= self.panes[pane_idx].tabs.len() {
            return;
        }
        let tab = self.panes[pane_idx].tabs.remove(tab_idx);
        // Keep it for Ctrl+Shift+T (its backup file stays until the
        // entry is evicted from the history).
        self.closed_tabs.push(tab);
        while self.closed_tabs.len() > self.closed_cap {
            let evicted = self.closed_tabs.remove(0);
            if let Some(b) = &evicted.backup {
                // A shared document's other view may still reference
                // this backup file; only delete it when nothing does.
                let referenced = self
                    .panes
                    .iter()
                    .any(|p| p.tabs.iter().any(|t| t.backup.as_ref() == Some(b)))
                    || self
                        .closed_tabs
                        .iter()
                        .any(|t| t.backup.as_ref() == Some(b));
                if !referenced {
                    let _ = self.store.remove_backup(b);
                }
            }
            // The history held this tab's document reference;
            // eviction is the last release.
            self.docs.release(evicted.doc_id);
        }
        self.session_dirty = true;
        let pane = &mut self.panes[pane_idx];
        if tab_idx < pane.active {
            // Closing a tab left of the active one must not switch it.
            pane.active -= 1;
        }
        if pane.active >= pane.tabs.len() {
            pane.active = pane.tabs.len().saturating_sub(1);
        }
        if pane.tabs.is_empty() {
            if self.panes.len() > 1 {
                self.remove_pane(pane_idx);
            } else {
                self.new_placeholder_in(0);
            }
        }
    }

    /// Remove an empty pane and collapse the layout.
    fn remove_pane(&mut self, pane_idx: usize) {
        if self.panes.len() <= 1 {
            return;
        }
        let layout = std::mem::replace(&mut self.layout, LayoutNode::Leaf { pane: 0 });
        self.layout = layout
            .remove_pane(pane_idx)
            .unwrap_or(LayoutNode::Leaf { pane: 0 });
        self.layout.renumber(pane_idx);
        let removed = self.panes.remove(pane_idx);
        for t in &removed.tabs {
            self.docs.release(t.doc_id);
        }
        if pane_idx < self.active_pane {
            self.active_pane -= 1;
        }
        self.active_pane = self.active_pane.min(self.panes.len() - 1);
    }

    fn split_pane(&mut self, dir: SplitDir) {
        let new_pane = self.panes.len();
        self.panes.push(Pane::default());
        self.layout.split(self.active_pane, new_pane, dir);
        self.active_pane = new_pane;
        self.new_tab_in(new_pane);
    }

    /// Close the active pane by merging its tabs into another pane.
    fn merge_pane(&mut self) {
        if self.panes.len() <= 1 {
            return;
        }
        let src = self.active_pane;
        let target = self
            .layout
            .leaves()
            .into_iter()
            .find(|p| *p != src)
            .unwrap_or(0);
        let tabs = std::mem::take(&mut self.panes[src].tabs);
        // A mirrored (shared) tab is just a view: merging closes the
        // view here instead of duplicating it in the target pane.
        // Count only *live* views: closed-tab history holds DocId
        // references for Ctrl+Shift+T and must not count as mirrors.
        let mut seen: HashSet<DocId> = self
            .panes
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != src)
            .flat_map(|(_, p)| p.tabs.iter().map(|t| t.doc_id))
            .collect();
        let mut moved = Vec::new();
        for t in tabs {
            if !seen.insert(t.doc_id) {
                self.docs.release(t.doc_id);
            } else {
                moved.push(t);
            }
        }
        let n = moved.len();
        self.panes[target].tabs.extend(moved);
        if n > 0 {
            self.panes[target].active = self.panes[target].tabs.len() - 1;
        }
        self.panes[src].active = 0;
        self.active_pane = target;
        self.remove_pane(src);
        self.session_dirty = true;
    }

    /// Re-read a tab from disk and drop its now-obsolete backup.
    fn reload_tab(&mut self, pi: usize, ti: usize) {
        // The document comes through the accessor; the tab's view
        // state is touched separately.
        let res = match self.tab_doc_mut(pi, ti) {
            Some(doc) => Some(doc.reload()),
            None => None,
        };
        let mut backup = None;
        let mut err = None;
        match res {
            Some(Ok(())) => {
                if let Some(tab) = self.panes.get_mut(pi).and_then(|p| p.tabs.get_mut(ti)) {
                    backup = tab.backup.take();
                    tab.bookmarks.clear();
                }
            }
            Some(Err(e)) => err = Some(e),
            None => {}
        }
        if let Some(b) = backup {
            let _ = self.store.remove_backup(&b);
        }
        if let Some(e) = err {
            self.dialog = Some(Dialog::Message {
                title: "Cannot reload file".into(),
                text: e.to_string(),
            });
        }
        self.session_dirty = true;
        self.mark_dirty();
    }

    fn move_tab_to_other(&mut self) {
        let tab = self.panes[self.active_pane].active;
        self.move_tab_from(self.active_pane, tab);
    }

    /// Move a tab to the next pane in layout order.
    fn move_tab_from(&mut self, src: usize, tab: usize) {
        if self.panes.len() <= 1 || src >= self.panes.len() || tab >= self.panes[src].tabs.len() {
            return;
        }
        let target = self
            .layout
            .leaves()
            .into_iter()
            .find(|p| *p != src)
            .unwrap_or(0);
        let moved = self.panes[src].tabs.remove(tab);
        self.panes[target].tabs.push(moved);
        self.panes[target].active = self.panes[target].tabs.len() - 1;
        self.active_pane = target;
        let pane = &mut self.panes[src];
        if tab < pane.active {
            pane.active -= 1;
        }
        if pane.active >= pane.tabs.len() {
            pane.active = pane.tabs.len().saturating_sub(1);
        }
        if self.panes[src].tabs.is_empty() {
            self.remove_pane(src);
            self.active_pane = self.active_pane.min(self.panes.len() - 1);
        }
        self.pending_ensure = true;
        self.session_dirty = true;
    }

    /// Mirror the tab at (`src`, `tab`) into the next pane (or drop
    /// its clone there if one already exists). A mirror is a real
    /// second tab sharing the same document (one more store
    /// reference): it edits, scrolls and closes like any tab, and
    /// the other view sees every change immediately.
    fn mirror_tab_from(&mut self, src: usize, tab: usize) {
        if self.panes.len() <= 1 {
            return;
        }
        let Some(src_tab) = self.panes.get(src).and_then(|p| p.tabs.get(tab)) else {
            return;
        };
        let doc_id = src_tab.doc_id;
        let rev = src_tab.doc(&self.docs).revision;
        let backup = src_tab.backup.clone();
        let lang = src_tab.lang;
        let large = src_tab.large;
        let scroll = src_tab.scroll;
        let scroll_x = src_tab.scroll_x;
        let src_preview = src_tab.preview.is_some();
        let src_path = src_tab.doc(&self.docs).path.clone();
        let target = self
            .layout
            .leaves()
            .into_iter()
            .find(|p| *p != src)
            .unwrap_or(0);
        if let Some(ti) = self.panes[target]
            .tabs
            .iter()
            .position(|t| t.doc_id == doc_id)
        {
            // Toggle off: drop the clone view. Its backup name is
            // shared with the surviving view, so the file is left
            // for that tab's autosave.
            let tab = self.panes[target].tabs.remove(ti);
            self.docs.release(tab.doc_id);
            let pane = &mut self.panes[target];
            if ti < pane.active {
                pane.active -= 1;
            }
            if pane.active >= pane.tabs.len() {
                pane.active = pane.tabs.len().saturating_sub(1);
            }
            self.session_dirty = true;
            if self.panes[target].tabs.is_empty() && self.panes.len() > 1 {
                self.remove_pane(target);
            }
        } else if self.docs.acquire(doc_id).is_some() {
            let mut tab = Tab::new(doc_id, rev);
            tab.backup = backup;
            tab.lang = lang;
            tab.large = large || src_preview;
            tab.scroll = scroll;
            tab.scroll_x = scroll_x;
            if src_preview {
                tab.preview = src_path
                    .as_deref()
                    .and_then(|p| waypad_core::LineView::open(p, 1).ok());
            }
            self.panes[target].tabs.push(tab);
            self.panes[target].active = self.panes[target].tabs.len() - 1;
            self.session_dirty = true;
        }
    }

    /// Close every tab except `keep` (or all tabs) - asking once
    /// when modified tabs would be discarded.
    fn request_bulk_close(&mut self, keep: Option<(usize, usize)>) {
        let mut targets = 0usize;
        let mut dirty = 0usize;
        for (pi, pane) in self.panes.iter().enumerate() {
            for ti in 0..pane.tabs.len() {
                if Some((pi, ti)) == keep {
                    continue;
                }
                targets += 1;
                if pane.tabs[ti].doc(&self.docs).dirty {
                    dirty += 1;
                }
            }
        }
        if targets == 0 {
            return;
        }
        if dirty > 0 {
            self.dialog = Some(Dialog::ConfirmDiscard { count: dirty, keep });
        } else {
            self.close_targets(keep);
        }
    }

    /// Close all tabs except `keep`. Indices are processed from the
    /// end so removals never invalidate the remaining targets.
    fn close_targets(&mut self, keep: Option<(usize, usize)>) {
        let mut targets = Vec::new();
        for (pi, pane) in self.panes.iter().enumerate() {
            for ti in 0..pane.tabs.len() {
                if Some((pi, ti)) == keep {
                    continue;
                }
                targets.push((pi, ti));
            }
        }
        targets.sort();
        for (pi, ti) in targets.into_iter().rev() {
            if pi < self.panes.len() && ti < self.panes[pi].tabs.len() {
                self.close_tab_now(pi, ti);
            }
        }
    }

    fn cycle_tab(&mut self, delta: isize) {
        let pane = &mut self.panes[self.active_pane];
        if pane.tabs.is_empty() {
            return;
        }
        let n = pane.tabs.len() as isize;
        pane.active = ((pane.active as isize + delta).rem_euclid(n)) as usize;
        self.pending_ensure = true;
        self.session_dirty = true;
    }

    // ---- quit ----

    /// Exit (File > Exit, Ctrl+Q): save this window and close *every*
    /// waypad window. Siblings are found through their pid files and
    /// told via SIGTERM, which their main loop turns into the same
    /// save-and-close path; on the next launch all windows (primary
    /// `session.json` plus every `windows/<id>.json` slot) restore.
    pub fn request_quit(&mut self) {
        if !self.quit_all {
            self.quit_all = true;
            self.signal_sibling_windows();
        }
        self.quitting = true;
        self.running = false;
    }

    /// Close Window (Ctrl+Shift+W, titlebar ×, compositor close):
    /// close only this window. If other windows keep running, its
    /// saved state is discarded so the next launch does not restore
    /// it; if it is the only running window, closing it any way
    /// saves everything like Exit (see `only_running_window`).
    /// With siblings running and unsaved changes present, closing
    /// would silently discard them (discarded state is not
    /// restored later), so ask first: save, discard, or cancel.
    pub fn request_close_window(&mut self) {
        if self.dialog.is_some() {
            return;
        }
        let dirty = self.dirty_doc_count();
        if dirty > 0 && !self.only_running_window() {
            self.dialog = Some(Dialog::ConfirmCloseWindow { count: dirty });
            return;
        }
        self.discard_close_window();
    }

    /// Distinct documents with unsaved changes (mirrored tabs share
    /// one). Read-only previews cannot be edited, never dirty.
    fn dirty_doc_count(&self) -> usize {
        let mut seen: HashSet<DocId> = HashSet::new();
        let mut n = 0;
        for pane in &self.panes {
            for tab in &pane.tabs {
                let doc = tab.doc(&self.docs);
                if doc.dirty && !doc.readonly && seen.insert(tab.doc_id) {
                    n += 1;
                }
            }
        }
        n
    }

    /// Close this window discarding its saved state (the
    /// close-without-restore path in `shutdown`).
    fn discard_close_window(&mut self) {
        self.pending_close_window_save = false;
        self.close_discards_state = true;
        self.quitting = true;
        self.running = false;
    }

    /// "Save & Close Window": save every dirty file-backed tab;
    /// untitled dirty tabs walk through Save-As pickers one by one
    /// (`pending_close_window_save` resumes on each completion).
    /// When nothing is dirty any more, close (discarding the now
    /// clean saved state, so the window is not restored).
    fn save_all_and_close_window(&mut self) {
        if matches!(self.dialog, Some(Dialog::ConfirmCloseWindow { .. })) {
            self.dialog = None;
        }
        let mut seen: HashSet<DocId> = HashSet::new();
        let mut targets: Vec<(usize, usize)> = Vec::new();
        for (pi, pane) in self.panes.iter().enumerate() {
            for (ti, tab) in pane.tabs.iter().enumerate() {
                let doc = tab.doc(&self.docs);
                if doc.dirty && !doc.readonly && doc.path.is_some() && seen.insert(tab.doc_id) {
                    targets.push((pi, ti));
                }
            }
        }
        for (p, t) in targets {
            self.save_tab(p, t);
        }
        if self.dialog.is_some() {
            // A save failed (error dialog): stay open; dismissing
            // the error clears any pending close.
            return;
        }
        let untitled = self.panes.iter().enumerate().find_map(|(pi, pane)| {
            pane.tabs
                .iter()
                .enumerate()
                .find(|(_, tab)| {
                    let d = tab.doc(&self.docs);
                    d.dirty && !d.readonly && d.path.is_none()
                })
                .map(|(ti, _)| (pi, ti))
        });
        if let Some((p, t)) = untitled {
            self.pending_close_window_save = true;
            self.save_tab(p, t); // opens the Save-As picker
            return;
        }
        if self.dirty_doc_count() == 0 {
            self.discard_close_window();
        }
    }

    /// Is this the only waypad window currently running (no live
    /// sibling pid in the registry)? Ephemeral per-instance windows
    /// are not multi-window participants and never count as such.
    fn only_running_window(&self) -> bool {
        if self.window_id.is_none() && self.session_lock.is_none() {
            return false;
        }
        let own = self.effective_window_id();
        self.store
            .window_pids()
            .iter()
            .all(|(id, pid)| id == own || !Store::process_alive(*pid))
    }

    /// Pid-registry id of this window: its slot id, or "main" for the
    /// primary window.
    fn effective_window_id(&self) -> &str {
        self.window_id.as_deref().unwrap_or("main")
    }

    /// Open a new empty window (Sublime-style): register its slot
    /// file, then spawn a process to show it (`--window <id>`). The
    /// slot makes the window restorable on the next launch and
    /// findable for Exit-all. Ephemeral per-instance windows (a
    /// second CLI launch while another owns the session) keep the
    /// old plain-spawn behavior: their store is a scratch namespace
    /// the child would not find the slot in.
    fn spawn_new_window(&mut self) {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let can_slot =
            self.persist_enabled && (self.session_lock.is_some() || self.window_id.is_some());
        if can_slot {
            let id = format!("win-{}", fresh_id());
            let state = WindowState {
                id: id.clone(),
                window: WindowSession {
                    width: self.normal_size.0,
                    height: self.normal_size.1,
                    maximized: false,
                    session_id: None,
                },
                layout: LayoutNode::Leaf { pane: 0 },
                panes: vec![PaneSession::default()],
                active_pane: 0,
                settings: self.settings.clone(),
                untitled_counter: self.untitled_counter,
                recent_files: self.recent_files.clone(),
                sidebar: None,
            }
            .sanitize();
            if self.store.save_window_state(&state).is_ok() {
                let _ = std::process::Command::new(exe)
                    .arg("--window")
                    .arg(&id)
                    .spawn();
                return;
            }
        }
        let _ = std::process::Command::new(exe).spawn();
    }

    fn signal_sibling_windows(&self) {
        let own = self.effective_window_id();
        let me = std::process::id();
        for (id, pid) in self.store.window_pids() {
            // Never signal ourselves (also guards stale pid files
            // that happen to name this process, e.g. in tests).
            if id == own || pid == me {
                continue;
            }
            if Store::process_alive(pid) {
                // SIGTERM: the sibling's handler turns it into a
                // graceful save-and-exit (see `main`).
                unsafe {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
            }
        }
    }

    /// Menu opened by Alt+<letter> (unique first letters).
    fn alt_menu_title(sym: u32) -> Option<&'static str> {
        use xkbcommon::xkb::keysyms::*;
        Some(match sym {
            s if s == KEY_f => "File",
            s if s == KEY_e => "Edit",
            s if s == KEY_g => "Goto",
            s if s == KEY_v => "View",
            s if s == KEY_t => "Tabs",
            s if s == KEY_n => "Encoding",
            s if s == KEY_h => "Help",
            _ => return None,
        })
    }

    /// Resolve the active menu level (top menu or open submenu) and
    /// its full action path.
    fn menu_level<'a>(
        menus: &'a [crate::ui::MenuDef],
        open: &str,
        sub: Option<&str>,
    ) -> Option<(&'a [crate::ui::MenuItem], Vec<String>)> {
        let m = menus.iter().find(|m| m.label == open)?;
        let mut path = vec![open.to_string()];
        let mut items: &'a [crate::ui::MenuItem] = &m.items;
        if let Some(sub) = sub {
            let rest = sub.strip_prefix(&format!("{open}/"))?;
            for label in rest.split('/') {
                let MenuItem::Submenu {
                    items: sub_items, ..
                } = items
                    .iter()
                    .find(|i| matches!(i, MenuItem::Submenu { label: l, .. } if l == label))?
                else {
                    return None;
                };
                path.push(label.to_string());
                items = sub_items;
            }
        }
        Some((items, path))
    }

    /// Keys while a menu dropdown is open. Returns true when consumed.
    fn menu_key(&mut self, sym: u32) -> bool {
        use xkbcommon::xkb::keysyms::*;
        let Some(open) = self.ui.open_menu.clone() else {
            return false;
        };
        let menus = self.build_menus();
        let Some(mi) = menus.iter().position(|m| m.label == open) else {
            self.ui.open_menu = None;
            return true;
        };
        let sub = self.ui.open_submenu.clone();
        let close_all = |app: &mut Self| {
            app.ui.open_menu = None;
            app.ui.open_submenu = None;
            app.ui.menu_sel = None;
            app.ui.submenu_sel = None;
            app.ui.submenu_kbd = false;
        };
        let in_submenu = sub.is_some() && self.ui.submenu_kbd;
        match sym {
            s if s == KEY_Escape => {
                close_all(self);
                true
            }
            s if s == KEY_Down || s == KEY_Up => {
                let active_sub = if in_submenu { sub.as_deref() } else { None };
                let Some((items, _)) = Self::menu_level(&menus, &open, active_sub) else {
                    close_all(self);
                    return true;
                };
                let n = items.len();
                if n == 0 {
                    return true;
                }
                let down = s == KEY_Down;
                let cur = if in_submenu {
                    self.ui.submenu_sel
                } else {
                    self.ui.menu_sel
                };
                let mut cur = match cur {
                    Some(c) => c,
                    None => {
                        if down {
                            usize::MAX
                        } else {
                            0
                        }
                    }
                };
                for _ in 0..n {
                    cur = if down {
                        cur.wrapping_add(1) % n
                    } else {
                        (cur + n - 1) % n
                    };
                    if !matches!(items[cur], MenuItem::Separator) {
                        break;
                    }
                }
                if in_submenu {
                    self.ui.submenu_sel = Some(cur);
                } else {
                    self.ui.menu_sel = Some(cur);
                }
                true
            }
            s if s == KEY_Left || s == KEY_Right => {
                if in_submenu && s == KEY_Left {
                    self.ui.open_submenu = None;
                    self.ui.submenu_sel = None;
                    self.ui.submenu_kbd = false;
                    return true;
                }
                if !in_submenu && s == KEY_Right {
                    if let Some(sel) = self.ui.menu_sel {
                        if let Some(MenuItem::Submenu { label, .. }) = menus[mi].items.get(sel) {
                            self.ui.open_submenu = Some(format!("{open}/{}", label));
                            self.ui.submenu_sel = None;
                            self.ui.submenu_kbd = true;
                            return true;
                        }
                    }
                }
                let n = menus.len();
                let next = if s == KEY_Right {
                    (mi + 1) % n
                } else {
                    (mi + n - 1) % n
                };
                self.ui.open_menu = Some(menus[next].label.to_string());
                self.ui.open_submenu = None;
                self.ui.menu_sel = None;
                self.ui.submenu_sel = None;
                self.ui.submenu_kbd = false;
                true
            }
            s if s == KEY_Return || s == KEY_KP_Enter => {
                let sel = if in_submenu {
                    self.ui.submenu_sel
                } else {
                    self.ui.menu_sel
                };
                if let Some(sel) = sel {
                    let active_sub = if in_submenu { sub.as_deref() } else { None };
                    let Some((items, path)) = Self::menu_level(&menus, &open, active_sub) else {
                        close_all(self);
                        return true;
                    };
                    let mut entered_submenu = false;
                    let act = match items.get(sel) {
                        Some(MenuItem::Action {
                            label,
                            enabled: true,
                            ..
                        }) => {
                            let mut p = path;
                            p.push(label.clone());
                            menu_action(&p)
                        }
                        Some(MenuItem::Submenu { label, .. }) if !in_submenu => {
                            entered_submenu = true;
                            self.ui.open_submenu = Some(format!("{open}/{}", label));
                            self.ui.submenu_sel = None;
                            self.ui.submenu_kbd = true;
                            None
                        }
                        _ => None,
                    };
                    if !entered_submenu {
                        close_all(self);
                    }
                    if let Some(a) = act {
                        self.exec_action(a);
                    }
                }
                true
            }
            _ => {
                // Any other key dismisses the menu.
                close_all(self);
                true
            }
        }
    }

    // ---- pointer ----

    /// On the sidebar's right-edge resize band?
    pub fn sidebar_edge_at(&self, x: f64, y: f64) -> bool {
        match (self.sidebar_rect, &self.sidebar) {
            (Some(sr), Some(sb)) if sb.visible => sidebar_edge_rect(sr).contains(x, y),
            _ => false,
        }
    }

    pub fn splitter_at(&self, x: f64, y: f64) -> Option<SplitterHit> {
        self.splitters
            .iter()
            .find(|s| s.rect.contains(x, y))
            .cloned()
    }
    pub fn on_pointer_press(&mut self, x: f64, y: f64, double: bool) {
        self.press_double = double;
        // A menu, context menu or modal dialog owns the press; it must
        // not switch the active pane or start a splitter drag behind it.
        if self.dialog.is_some() || self.ui.open_menu.is_some() || self.ctx_menu.is_some() {
            return;
        }
        if let Some(sp) = self.splitter_at(x, y) {
            self.dragging_split = Some(sp.path);
            return;
        }
        for (i, p) in self.panes.iter().enumerate() {
            if p.rect.contains(x, y) {
                self.active_pane = i;
            }
        }
    }

    // ---- keyboard ----

    pub fn dialog_field_focused(&self) -> bool {
        self.dialog.is_some()
    }

    /// Word-wrap visual up/down for every cursor of the active
    /// tab. Returns false when there is a single cursor (the
    /// caller's primary-only path handles it) or when any cursor
    /// has no visual target (caller falls back to logical moves).
    fn wrap_move_cursors(&mut self, up: bool, shift: bool) -> bool {
        let Some(pane) = self.panes.get_mut(self.active_pane) else {
            return false;
        };
        if pane.tabs.is_empty() {
            return false;
        }
        let tw = self.settings.tab_width;
        let tab = &mut pane.tabs[pane.active];
        let cursors = tab.doc(&self.docs).all_cursors();
        if cursors.len() <= 1 {
            return false;
        }
        let mut targets = Vec::with_capacity(cursors.len());
        for c in &cursors {
            match tab
                .wrap
                .visual_move_cached(tab.doc(&self.docs), c.caret, up, tw, c.goal)
            {
                Some(t) => targets.push(t),
                None => return false,
            }
        }
        tab.doc_mut(&mut self.docs)
            .apply_cursor_targets(&targets, shift);
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_key(
        &mut self,
        qh: &QueueHandle<App>,
        conn: &Connection,
        sym: u32,
        ctrl: bool,
        shift: bool,
        alt: bool,
        utf8: &str,
    ) {
        use xkbcommon::xkb::keysyms::*;
        // Alt+<letter> opens the matching menu.
        if alt && !ctrl {
            if let Some(title) = Self::alt_menu_title(sym) {
                self.ui.open_menu = Some(title.to_string());
                self.ui.open_submenu = None;
                self.ui.menu_sel = None;
                return;
            }
        }
        // Keyboard navigation of an open menu.
        if self.ui.open_menu.is_some() && self.menu_key(sym) {
            return;
        }
        // Escape closes transient UI first.
        if sym == KEY_Escape {
            if self.ctx_menu.is_some() {
                self.ctx_menu = None;
                return;
            }
            if self.ui.open_menu.is_some() {
                self.ui.open_menu = None;
                self.ui.open_submenu = None;
                return;
            }
            if self.lsp_hover.is_some() {
                self.lsp_hover = None;
                return;
            }
            if self.find.open {
                self.find.open = false;
                self.ui.focus = None;
                return;
            }
        }
        // Ctrl+K chord: D skip occurrence, U/L case, K kill to line
        // end, BackSpace kill to line start.
        if let Some(first) = self.chord.take() {
            if first == KEY_k && ctrl {
                match sym {
                    s if s == KEY_d => {
                        if let Some(doc) = self.active_doc_mut() {
                            doc.skip_next_occurrence();
                        }
                        self.pending_ensure = true;
                        return;
                    }
                    s if s == KEY_o => {
                        self.open_folder_dialog();
                        return;
                    }
                    s if s == KEY_b => {
                        self.exec_action(Action::ToggleSidebar);
                        return;
                    }
                    s if s == KEY_u => {
                        self.exec_action(Action::UpperCase);
                        return;
                    }
                    s if s == KEY_l => {
                        self.exec_action(Action::LowerCase);
                        return;
                    }
                    s if s == KEY_k => {
                        if let Some(doc) = self.active_doc_mut() {
                            doc.delete_to_line_end();
                        }
                        self.backup_due = true;
                        return;
                    }
                    s if s == KEY_BackSpace => {
                        if let Some(doc) = self.active_doc_mut() {
                            doc.delete_to_line_start();
                        }
                        self.backup_due = true;
                        return;
                    }
                    _ => {}
                }
            }
        }
        if ctrl {
            match sym {
                s if s == KEY_n && shift => {
                    self.exec_action(Action::NewWindow);
                    return;
                }
                s if s == KEY_n => {
                    self.new_tab_in(self.active_pane);
                    return;
                }
                s if s == KEY_o => {
                    self.open_files_dialog();
                    return;
                }
                s if s == KEY_p => {
                    self.open_quick_open();
                    return;
                }
                s if s == KEY_w && shift => {
                    self.exec_action(Action::CloseWindow);
                    return;
                }
                s if s == KEY_w => {
                    let t = self.panes[self.active_pane].active;
                    self.request_close_tab(self.active_pane, t);
                    return;
                }
                s if s == KEY_t && shift => {
                    self.exec_action(Action::ReopenClosedTab);
                    return;
                }
                s if s == KEY_q => {
                    self.request_quit();
                    return;
                }
                s if s == KEY_f => {
                    self.open_find(false);
                    return;
                }
                s if s == KEY_h => {
                    self.open_find(true);
                    return;
                }
                s if s == KEY_g => {
                    self.goto_dialog();
                    return;
                }
                s if s == KEY_Tab => {
                    self.cycle_tab(if shift { -1 } else { 1 });
                    return;
                }
                s if (s == KEY_plus || s == KEY_equal) && alt => {
                    self.exec_action(Action::SidebarFontIn);
                    return;
                }
                s if s == KEY_minus && alt => {
                    self.exec_action(Action::SidebarFontOut);
                    return;
                }
                s if s == KEY_0 && alt => {
                    self.exec_action(Action::SidebarFontReset);
                    return;
                }
                s if s == KEY_plus || s == KEY_equal => {
                    self.settings.font_size = (self.settings.font_size + 1.0).min(32.0);
                    self.session_dirty = true;
                    return;
                }
                s if s == KEY_minus => {
                    self.settings.font_size = (self.settings.font_size - 1.0).max(8.0);
                    self.session_dirty = true;
                    return;
                }
                s if s == KEY_0 => {
                    self.settings.font_size = 13.0;
                    self.session_dirty = true;
                    return;
                }
                s if s == KEY_slash => {
                    self.exec_action(Action::ToggleComment);
                    return;
                }
                s if s == KEY_b => {
                    if shift {
                        if let Some(doc) = self.active_doc_mut() {
                            editor::select_between_brackets(doc);
                        }
                        self.pending_ensure = true;
                    } else {
                        self.exec_action(Action::GotoBracket);
                    }
                    return;
                }
                _ => {}
            }
        }
        if ctrl && sym == KEY_k {
            self.chord = Some(KEY_k);
            return;
        }
        // Ctrl+D selects the word, then adds occurrences one by
        // one (Sublime style; add_next_occurrence). Ctrl+Shift+D
        // duplicates the line, as the menu advertises. Ctrl+U
        // undoes the last Ctrl+D step. Placed after the chord
        // block so Ctrl+K Ctrl+D still skips.
        if ctrl && sym == KEY_d {
            self.exec_action(if shift {
                Action::DuplicateLine
            } else {
                Action::NextOccurrence
            });
            return;
        }
        if ctrl && sym == KEY_u {
            if let Some(doc) = self.active_doc_mut() {
                doc.soft_undo_cursor();
            }
            return;
        }
        if ctrl && alt && (sym == KEY_Up || sym == KEY_Down) {
            let line = self.active_doc().map(|d| d.caret.line).unwrap_or(0);
            let col = self.active_doc().map(|d| d.caret.col).unwrap_or(0);
            if let Some(doc) = self.active_doc_mut() {
                let target = if sym == KEY_Up {
                    line.saturating_sub(1)
                } else {
                    (line + 1).min(doc.len_lines() - 1)
                };
                let col = col.min(doc.buffer.line_len(target));
                doc.add_cursor(Pos::new(target, col), None);
            }
            self.pending_ensure = true;
            return;
        }
        if !ctrl && sym == KEY_F5 {
            self.exec_action(Action::InsertDateTime);
            return;
        }
        if sym == KEY_F6 {
            self.exec_action(if shift {
                Action::PrevPane
            } else {
                Action::NextPane
            });
            return;
        }
        if sym == KEY_F12 && !ctrl && !alt {
            self.exec_action(if shift {
                Action::FindReferences
            } else {
                Action::GotoDefinition
            });
            return;
        }
        if sym == KEY_F2 {
            let (pi, ti) = (self.active_pane, self.panes[self.active_pane].active);
            let mut jumped = false;
            if let Some(tab) = self.panes.get_mut(pi).and_then(|p| p.tabs.get_mut(ti)) {
                let line = tab.doc(&self.docs).caret.line;
                if ctrl {
                    if !tab.bookmarks.remove(&line) {
                        tab.bookmarks.insert(line);
                    }
                } else if let Some(target) = next_bookmark(&tab.bookmarks, line, !shift) {
                    tab.doc_mut(&mut self.docs)
                        .set_caret(Pos::new(target, 0), false);
                    jumped = true;
                }
            }
            if jumped {
                self.pending_ensure = true;
            }
            return;
        }
        // Wrapped lines: up/down move by visual row, keeping the
        // column inside the row. With several cursors every
        // cursor moves visually (falling back to logical
        // movement when one has no visual target).
        if self.settings.word_wrap && !ctrl && (sym == KEY_Up || sym == KEY_Down) {
            if self.wrap_move_cursors(sym == KEY_Up, shift) {
                self.pending_ensure = true;
                self.reset_blink();
                return;
            }
            let Some(pane) = self.panes.get_mut(self.active_pane) else {
                return;
            };
            if pane.tabs.is_empty() {
                return;
            }
            let tw = self.settings.tab_width;
            let tab = &mut pane.tabs[pane.active];
            if let Some((target, goal)) = tab.wrap.visual_move_cached(
                tab.doc(&self.docs),
                tab.doc(&self.docs).caret,
                sym == KEY_Up,
                tw,
                tab.doc(&self.docs).goal_col(),
            ) {
                let doc = tab.doc_mut(&mut self.docs);
                doc.click_caret(target, shift);
                // click_caret resets the goal; a vertical move keeps it.
                doc.set_goal_col(goal);
                self.pending_ensure = true;
                self.reset_blink();
                return;
            }
        }
        // A mapped preview tab scrolls instead of editing.
        {
            let Some(pane) = self.panes.get_mut(self.active_pane) else {
                return;
            };
            if pane.tabs.is_empty() {
                return;
            }
            let tab = &mut pane.tabs[pane.active];
            if let Some(lines) = tab.preview.as_ref().map(|p| p.line_count()) {
                let lh = tab.line_h.max(1.0);
                let max = (lines as f64 * lh - tab.view_h).max(0.0);
                let handled = match sym {
                    s if s == KEY_Down => {
                        tab.scroll += lh;
                        true
                    }
                    s if s == KEY_Up => {
                        tab.scroll -= lh;
                        true
                    }
                    s if s == KEY_Page_Down => {
                        tab.scroll += tab.view_h;
                        true
                    }
                    s if s == KEY_Page_Up => {
                        tab.scroll -= tab.view_h;
                        true
                    }
                    s if s == KEY_Home => {
                        tab.scroll = 0.0;
                        true
                    }
                    s if s == KEY_End => {
                        tab.scroll = max;
                        true
                    }
                    _ => false,
                };
                if handled {
                    tab.scroll = tab.scroll.clamp(0.0, max);
                    self.mark_dirty();
                    return;
                }
            }
        }
        // Editor keys for the active tab.
        let effect = {
            let Some(pane) = self.panes.get_mut(self.active_pane) else {
                return;
            };
            if pane.tabs.is_empty() {
                return;
            }
            let tab = &mut pane.tabs[pane.active];
            editor::handle_key(
                tab.doc_mut(&mut self.docs),
                sym,
                ctrl,
                shift,
                alt,
                utf8,
                self.settings.tab_width,
            )
        };
        match effect {
            EditEffect::Handled => {
                self.pending_ensure = true;
                self.backup_due = true;
                self.reset_blink();
                self.lsp_hover = None;
            }
            EditEffect::Copy => {
                let text = self.selected_or_line_text();
                if let Some(t) = text {
                    self.set_clipboard(qh, t);
                }
            }
            EditEffect::Cut => {
                let text = self.selected_or_line_text();
                if let Some(t) = text {
                    self.set_clipboard(qh, t);
                    if let Some(doc) = self.active_doc_mut() {
                        // No selection: cut the whole line.
                        if !doc.delete_selection() {
                            doc.delete_lines();
                        }
                    }
                    self.pending_ensure = true;
                    self.backup_due = true;
                }
            }
            EditEffect::Paste => {
                if let Some(text) = self.clipboard_text(conn) {
                    if let Some(doc) = self.active_doc_mut() {
                        doc.paste_multi(&text);
                    }
                    self.pending_ensure = true;
                    self.backup_due = true;
                }
            }
            EditEffect::Save => {
                let t = self.panes[self.active_pane].active;
                self.save_tab(self.active_pane, t);
            }
            EditEffect::SaveAs => {
                let t = self.panes[self.active_pane].active;
                self.save_as_tab(self.active_pane, t);
            }
            EditEffect::Find => self.open_find(false),
            EditEffect::Replace => self.open_find(true),
            EditEffect::Goto => self.goto_dialog(),
            EditEffect::NotHandled => {}
        }
    }

    /// Clipboard text for keyboard copy/cut: every selection (joined
    /// by newlines) when any exists, otherwise the caret line.
    fn selected_or_line_text(&self) -> Option<String> {
        self.panes
            .get(self.active_pane)
            .and_then(|p| p.tabs.get(p.active))
            .map(|t| {
                let d = t.doc(&self.docs);
                d.all_selected_text()
                    .unwrap_or_else(|| d.text_for_clipboard())
            })
    }

    fn open_find(&mut self, replace: bool) {
        self.find.open = true;
        self.find.replace = replace;
        // The "In files" row and the replace row share the second
        // line: entering Replace leaves In files mode so the focused
        // `find_r` field is actually drawn.
        if replace {
            self.find.in_files = false;
        }
        // Prefill with the selection.
        if let Some(sel) = self.active_doc().and_then(|d| d.selected_text()) {
            self.find.query = sel;
        }
        if self.find.dir.is_empty() {
            self.find.dir = self
                .active_doc()
                .and_then(|d| d.path.as_ref())
                .and_then(|p| p.parent())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| {
                    std::env::current_dir()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                });
        }
        let id = if replace { "find_r" } else { "find_q" };
        let len = if replace {
            self.find.replacement.len()
        } else {
            self.find.query.len()
        };
        self.ui.focus_field(id, len, true);
    }

    /// Workspace root for Ctrl+P: the open folder sidebar, else the
    /// active file's directory, else the launch directory.
    fn quick_open_root(&self) -> PathBuf {
        if let Some(sb) = self.sidebar.as_ref() {
            if sb.root.is_dir() {
                return sb.root.clone();
            }
        }
        if let Some(dir) = self
            .active_doc()
            .and_then(|d| d.path.as_ref())
            .and_then(|p| p.parent())
            .filter(|p| p.is_dir())
        {
            return dir.to_path_buf();
        }
        if let Some(dir) = self
            .recent_files
            .first()
            .and_then(|p| Path::new(p).parent())
            .filter(|p| p.is_dir())
        {
            return dir.to_path_buf();
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    fn quick_open_seeds(&self) -> Vec<PathBuf> {
        let mut seeds = Vec::new();
        if let Some(p) = self
            .panes
            .get(self.active_pane)
            .and_then(|p| p.tabs.get(p.active))
            .and_then(|t| t.doc(&self.docs).path.clone())
        {
            seeds.push(p);
        }
        for pane in &self.panes {
            for tab in &pane.tabs {
                if let Some(p) = &tab.doc(&self.docs).path {
                    seeds.push(p.clone());
                }
            }
        }
        for p in &self.recent_files {
            seeds.push(PathBuf::from(p));
        }
        seeds
    }

    /// Ctrl+P (Sublime Goto Anything): fuzzy file palette over open
    /// tabs, recent files and the workspace folder. Pressing again or
    /// Escape closes it.
    fn open_quick_open(&mut self) {
        if matches!(self.dialog, Some(Dialog::QuickOpen { .. })) {
            self.dialog = None;
            self.ui.focus = None;
            self.mark_dirty();
            return;
        }
        if self.dialog.is_some() {
            return;
        }
        let root = self.quick_open_root();
        let seeds = self.quick_open_seeds();
        let files = waypad_core::quickopen::collect_files(&root, &seeds, 10_000);
        let matches = waypad_core::quickopen::filter_indices(&files, "", 500);
        self.dialog = Some(Dialog::QuickOpen {
            query: String::new(),
            files,
            matches,
            filtered_query: String::new(),
            selected: 0,
            scroll: 0.0,
            root,
        });
        self.ui.focus_field("quickopen_q", 0, false);
        self.mark_dirty();
    }

    fn goto_dialog(&mut self) {
        let line = self.active_doc().map(|d| d.caret.line + 1).unwrap_or(1);
        self.dialog = Some(Dialog::GoTo {
            text: line.to_string(),
        });
        let len = line.to_string().len();
        self.ui.focus_field("goto_field", len, true);
    }

    fn goto_line(&mut self, text: &str) {
        let n: usize = text.trim().parse().unwrap_or(1);
        if let Some(doc) = self.active_doc_mut() {
            let line = (n.saturating_sub(1)).min(doc.len_lines() - 1);
            doc.set_caret(Pos::new(line, 0), false);
        }
        self.pending_ensure = true;
    }

    // ---- language servers (LSP) ----

    /// Workspace root for a document: the open folder if any, else
    /// the document's own directory.
    fn lsp_root(&self, doc_path: &Path) -> PathBuf {
        if let Some(sb) = self
            .sidebar
            .as_ref()
            .filter(|s| s.visible && s.root.is_dir())
        {
            return abs_path(&sb.root);
        }
        abs_path(doc_path)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/"))
    }

    /// Feed the hub the current set of syncable buffers: file-backed,
    /// supported language, not read-only/mapped/large. The buffer
    /// text is only copied when the hub revision differs.
    fn lsp_sync(&mut self) {
        if !self.settings.lsp_enabled || std::env::var_os("WAYPAD_DISABLE_LSP").is_some() {
            if self.lsp.has_clients() {
                self.lsp.shutdown_all();
                self.lsp_hover = None;
                self.lsp_dwell_pos = None;
            }
            return;
        }
        let mut seen: HashSet<DocId> = HashSet::new();
        let mut wanted: Vec<crate::lsp_client::SyncDoc> = Vec::new();
        let mut by_uri: HashMap<String, DocId> = HashMap::new();
        for pane in &self.panes {
            for tab in &pane.tabs {
                if !seen.insert(tab.doc_id) {
                    continue; // mirrored views sync once per document
                }
                let doc = tab.doc(&self.docs);
                if doc.path.is_none() || doc.readonly || doc.mapped || tab.large {
                    continue;
                }
                let path = doc.path.as_deref().unwrap();
                let Some(spec) = waypad_core::lsp::server_for_path(path) else {
                    continue;
                };
                let Some(language_id) = waypad_core::lsp::language_id_for_path(path) else {
                    continue;
                };
                let Some(command) = waypad_core::lsp::resolve_command(spec) else {
                    continue;
                };
                let uri = doc_uri(doc).unwrap();
                let root = self.lsp_root(path);
                by_uri.insert(uri.clone(), tab.doc_id);
                wanted.push(crate::lsp_client::SyncDoc {
                    uri,
                    language_id: language_id.to_string(),
                    root_uri: waypad_core::lsp::path_to_uri(&root),
                    root_name: root
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "workspace".to_string()),
                    server_name: waypad_core::lsp::command_name(&command),
                    command,
                    revision: doc.revision,
                });
            }
        }
        let docs_store = &self.docs;
        let text_for = |_: &crate::lsp_client::ClientKey, uri: &str| -> String {
            by_uri
                .get(uri)
                .and_then(|id| docs_store.get(*id))
                .map(|d| d.text())
                .unwrap_or_default()
        };
        for effect in self.lsp.sync(wanted, text_for) {
            self.lsp_apply(effect);
        }
    }

    fn lsp_apply(&mut self, effect: crate::lsp_client::LspEffect) {
        use crate::lsp_client::LspEffect;
        match effect {
            LspEffect::Diagnostics { uri, diagnostics } => {
                // Convert UTF-16 ranges to char columns with the
                // document's current lines (diagnostics for a doc
                // that has since closed convert against nothing and
                // are dropped by storing an empty set).
                let converted: Vec<waypad_core::lsp::Diagnostic> = {
                    let found = self.panes.iter().flat_map(|p| p.tabs.iter()).find_map(|t| {
                        let d = t.doc(&self.docs);
                        (doc_uri(d).as_deref() == Some(uri.as_str())).then(|| {
                            let last = d.len_lines().saturating_sub(1);
                            let line_text = |l: u32| d.buffer.line((l as usize).min(last));
                            diagnostics
                                .iter()
                                .map(|dg| waypad_core::lsp::Diagnostic {
                                    start: waypad_core::lsp::lsp_to_pos(
                                        &line_text(dg.start_line),
                                        dg.start_line.min(last as u32),
                                        dg.start_char,
                                    ),
                                    end: waypad_core::lsp::lsp_to_pos(
                                        &line_text(dg.end_line),
                                        dg.end_line.min(last as u32),
                                        dg.end_char,
                                    ),
                                    severity: dg.severity,
                                    message: dg.message.clone(),
                                    source: dg.source.clone(),
                                })
                                .collect::<Vec<_>>()
                        })
                    });
                    found.unwrap_or_default()
                };
                self.lsp.set_diagnostics(uri, converted);
                self.mark_dirty();
            }
            LspEffect::Hover { anchor, text } => {
                self.lsp_hover = Some((
                    text,
                    anchor.0,
                    anchor.1,
                    Instant::now() + std::time::Duration::from_secs(6),
                ));
                self.mark_dirty();
            }
            LspEffect::Definition(loc) => self.lsp_goto_location(loc),
            LspEffect::References(locations) => self.lsp_show_references(locations),
            LspEffect::Status(s) => {
                self.status_msg = Some(s);
                self.mark_dirty();
            }
        }
    }

    fn lsp_goto_location(&mut self, loc: waypad_core::lsp::LspLocation) {
        let Some(path) = waypad_core::lsp::uri_to_path(&loc.uri) else {
            self.status_msg = Some("LSP: definition is not a file".to_string());
            return;
        };
        if !path.is_file() {
            self.status_msg = Some(format!("LSP: no such file: {}", path.display()));
            return;
        }
        self.open_path(&path);
        let canon = std::fs::canonicalize(&path).ok();
        for (pi, pane) in self.panes.iter().enumerate() {
            for (ti, tab) in pane.tabs.iter().enumerate() {
                let same = match (&tab.doc(&self.docs).path, &canon) {
                    (Some(a), Some(b)) => std::fs::canonicalize(a).ok().as_ref() == Some(b),
                    (Some(a), None) => a == &path,
                    _ => false,
                };
                if same {
                    self.active_pane = pi;
                    self.panes[pi].active = ti;
                    if let Some(doc) = self.tab_doc_mut(pi, ti) {
                        let last = doc.len_lines().saturating_sub(1);
                        let line = (loc.line as usize).min(last);
                        let text = doc.buffer.line(line);
                        let pos = waypad_core::lsp::lsp_to_pos(
                            &text,
                            loc.line.min(last as u32),
                            loc.character,
                        );
                        doc.set_caret(pos, false);
                    }
                    self.pending_ensure = true;
                    self.mark_dirty();
                    return;
                }
            }
        }
    }

    /// Show reference locations in the Find-in-Files results panel
    /// (clicking a hit opens it via the existing OpenHit path; the
    /// query word gives OpenHit its selection length).
    fn lsp_show_references(&mut self, locations: Vec<waypad_core::lsp::LspLocation>) {
        if locations.is_empty() {
            self.status_msg = Some("No references found".to_string());
            return;
        }
        // Word at the caret: the find field shows it, and OpenHit
        // selects this many chars at each hit.
        let word = self
            .active_doc()
            .map(|d| {
                let (lo, hi) = d.buffer.word_span(d.caret);
                d.buffer.slice(lo, hi)
            })
            .unwrap_or_default();
        // Resolve lines/columns first (open buffers win over disk,
        // so unsaved text is what gets shown and clicked). Line
        // texts are cached per (path, line): references repeat files.
        let mut resolved: Vec<waypad_core::Hit> = Vec::new();
        let mut line_cache: Vec<((PathBuf, usize), Option<String>)> = Vec::new();
        for loc in &locations {
            let Some(path) = waypad_core::lsp::uri_to_path(&loc.uri) else {
                continue;
            };
            let line_no = loc.line as usize;
            let cached = line_cache
                .iter()
                .find(|((p, l), _)| *p == path && *l == line_no)
                .map(|(_, t)| t.clone());
            let text = match cached {
                Some(t) => t,
                None => {
                    let canon = path.canonicalize().ok();
                    let open = self.panes.iter().flat_map(|p| p.tabs.iter()).find_map(|t| {
                        let d = t.doc(&self.docs);
                        let same = match (d.path.as_deref(), &canon) {
                            (Some(a), Some(b)) => std::fs::canonicalize(a).ok().as_ref() == Some(b),
                            (Some(a), None) => a == path.as_path(),
                            _ => false,
                        };
                        same.then(|| {
                            d.buffer
                                .line(line_no.min(d.len_lines().saturating_sub(1)))
                                .into_owned()
                        })
                    });
                    let text = open.or_else(|| file_line(&path, line_no));
                    line_cache.push(((path.clone(), line_no), text.clone()));
                    text
                }
            };
            let (col, line_text) = match &text {
                Some(t) => (waypad_core::lsp::utf16_to_char(t, loc.character), t.clone()),
                // File unreadable (deleted since?): keep the raw
                // UTF-16 column as a best-effort char column.
                None => (loc.character as usize, String::new()),
            };
            resolved.push(waypad_core::Hit {
                path,
                line: line_no,
                col,
                text: line_text,
            });
        }
        let mut hits = resolved;
        hits.sort_by_key(|h| (h.path.clone(), h.line, h.col));
        if hits.is_empty() {
            self.status_msg = Some("No references found".to_string());
            return;
        }
        self.find.query = word;
        self.find.dir = hits
            .first()
            .and_then(|h| h.path.parent().map(|p| p.display().to_string()))
            .unwrap_or_default();
        self.find.hits = hits;
        self.find.hits_scroll = 0.0;
        self.find.open = true;
        self.find.in_files = true;
        self.find.replace = false;
        self.ui.focus = None;
        self.status_msg = Some(format!("{} reference(s)", self.find.hits.len()));
        self.mark_dirty();
    }

    /// (uri, line, utf16 char) at the active caret, for requests.
    fn lsp_caret_request(&self) -> Option<(String, u32, u32)> {
        let doc = self.active_doc()?;
        let uri = doc_uri(doc)?;
        let line_text = doc.buffer.line(doc.caret.line);
        let (line, character) = waypad_core::lsp::pos_to_lsp(&line_text, doc.caret);
        Some((uri, line, character))
    }

    fn lsp_request_definition(&mut self) {
        if !self.settings.lsp_enabled || std::env::var_os("WAYPAD_DISABLE_LSP").is_some() {
            self.status_msg = Some("LSP is disabled (View menu)".to_string());
            return;
        }
        match self.lsp_caret_request() {
            Some((uri, line, character)) if self.lsp.request_definition(&uri, line, character) => {}
            _ => {
                self.status_msg = Some("No LSP server for this file".to_string());
            }
        }
    }

    fn lsp_request_references(&mut self) {
        if !self.settings.lsp_enabled || std::env::var_os("WAYPAD_DISABLE_LSP").is_some() {
            self.status_msg = Some("LSP is disabled (View menu)".to_string());
            return;
        }
        match self.lsp_caret_request() {
            Some((uri, line, character)) if self.lsp.request_references(&uri, line, character) => {}
            _ => {
                self.status_msg = Some("No LSP server for this file".to_string());
            }
        }
    }

    fn lsp_request_hover_at_caret(&mut self) {
        if !self.settings.lsp_enabled || std::env::var_os("WAYPAD_DISABLE_LSP").is_some() {
            self.status_msg = Some("LSP is disabled (View menu)".to_string());
            return;
        }
        let anchor = self
            .ui
            .caret_rects
            .first()
            .map(|r| (r.x, r.y))
            .unwrap_or((10.0, 10.0));
        match self.lsp_caret_request() {
            Some((uri, line, character))
                if self.lsp.request_hover(&uri, line, character, anchor) => {}
            _ => {
                self.status_msg = Some("No LSP server for this file".to_string());
            }
        }
    }

    fn lsp_send_save(&mut self, path: &Path) {
        let uri = waypad_core::lsp::path_to_uri(&abs_path(path));
        self.lsp.send_did_save(&uri);
    }

    /// Mouse-dwell hover: while the pointer rests over the active
    /// editor for ~700 ms, ask the server about the word under it
    /// (once per position). Moving away dismisses the popup.
    fn lsp_hover_dwell(&mut self, ui: &Ui) {
        let (px, py) = ui.st.pointer;
        if let Some((_, ax, ay, _)) = self.lsp_hover {
            if (px - ax).abs() > 6.0 || (py - ay).abs() > 6.0 {
                self.lsp_hover = None;
            }
        }
        let eligible = self.settings.lsp_enabled
            && self.dialog.is_none()
            && !ui.st.modal
            && self.ctx_menu.is_none()
            && ui.st.open_menu.is_none()
            && ui.st.focus.is_none()
            && !self.left_down;
        if !eligible {
            self.lsp_dwell = None;
            return;
        }
        let target: Option<(String, u32, u32)> = {
            let Some(pane) = self.panes.get_mut(self.active_pane) else {
                return;
            };
            if pane.tabs.is_empty() || !pane.editor_rect.contains(px, py) {
                None
            } else {
                let style = EditorStyle {
                    font_size: self.settings.font_size,
                    tab_width: self.settings.tab_width,
                    show_line_numbers: self.settings.show_line_numbers,
                    word_wrap: self.settings.word_wrap,
                    show_indent_guides: self.settings.show_indent_guides,
                    show_whitespace: self.settings.show_whitespace,
                };
                let tab = &mut pane.tabs[pane.active];
                let pos = editor::pos_at_point(
                    ui,
                    tab.doc(&self.docs),
                    pane.editor_rect,
                    tab.scroll,
                    tab.scroll_x,
                    &style,
                    &mut tab.wrap,
                    px,
                    py,
                );
                let doc = tab.doc(&self.docs);
                doc_uri(doc).map(|uri| {
                    let line_text = doc.buffer.line(pos.line);
                    let (line, character) = waypad_core::lsp::pos_to_lsp(&line_text, pos);
                    (uri, line, character)
                })
            }
        };
        let Some((uri, line, character)) = target else {
            self.lsp_dwell = None;
            self.lsp_dwell_pos = None;
            return;
        };
        match self.lsp_dwell {
            Some((x, y, since)) if (px - x).abs() <= 2.0 && (py - y).abs() <= 2.0 => {
                if since.elapsed() >= std::time::Duration::from_millis(700)
                    && self.lsp_dwell_pos.as_ref().is_none_or(|(u, p)| {
                        *u != uri || *p != Pos::new(line as usize, character as usize)
                    })
                {
                    // Record by char pos approximation: the stored
                    // key only needs to differ when the pointer moves
                    // to a new word; utf16 char is close enough to
                    // distinguish positions on one line (monotonic).
                    if self.lsp.request_hover(&uri, line, character, (px, py)) {
                        self.lsp_dwell_pos =
                            Some((uri, Pos::new(line as usize, character as usize)));
                    }
                }
            }
            _ => {
                self.lsp_dwell = Some((px, py, Instant::now()));
                self.lsp_dwell_pos = None;
            }
        }
    }

    /// Event-loop tick work for language servers (called from
    /// `App::tick`): drain the wake pipe, apply responses, sync.
    pub fn lsp_tick(&mut self) {
        self.lsp.drain_wake();
        for effect in self.lsp.poll() {
            self.lsp_apply(effect);
        }
        self.lsp_sync();
        if let Some((_, _, _, until)) = &self.lsp_hover {
            if Instant::now() >= *until {
                self.lsp_hover = None;
                self.mark_dirty();
            }
        }
    }

    // ---- actions ----

    fn exec_action(&mut self, action: Action) {
        match action {
            Action::NewTabIn(p) => {
                let p = if p == usize::MAX { self.active_pane } else { p };
                self.new_tab_in(p)
            }
            // Each window is its own process (one toplevel per
            // process); "New Window" registers a fresh empty slot
            // and spawns a process to show it. "Close Window"
            // closes only this window and discards its saved state.
            Action::NewWindow => {
                // Tests that navigate menus must not spawn real
                // instances (they would restore sessions and open
                // windows).
                if !cfg!(test) {
                    self.spawn_new_window();
                }
            }
            Action::CloseWindow => self.request_close_window(),
            Action::Open => self.open_files_dialog(),
            Action::OpenFolder => self.open_folder_dialog(),
            Action::QuickOpen => self.open_quick_open(),
            Action::ToggleSidebar => match self.sidebar.as_mut() {
                Some(sb) => {
                    sb.visible = !sb.visible;
                    self.session_dirty = true;
                }
                // Nothing open: "Show Sidebar" asks for a folder.
                None => self.open_folder_dialog(),
            },
            Action::OpenPath(p) => self.open_path(&p),
            Action::Save => {
                let t = self.panes[self.active_pane].active;
                self.save_tab(self.active_pane, t);
            }
            Action::SaveAs => {
                let t = self.panes[self.active_pane].active;
                self.save_as_tab(self.active_pane, t);
            }
            Action::CloseTabAt(p, t) => self.request_close_tab(p, t),
            Action::CloseActiveTab => {
                let t = self.panes[self.active_pane].active;
                self.request_close_tab(self.active_pane, t);
            }
            Action::Quit => self.request_quit(),
            Action::Undo => {
                if let Some(d) = self.active_doc_mut() {
                    if d.undo() {
                        self.backup_due = true;
                    }
                }
                self.pending_ensure = true;
            }
            Action::Redo => {
                if let Some(d) = self.active_doc_mut() {
                    if d.redo() {
                        self.backup_due = true;
                    }
                }
                self.pending_ensure = true;
            }
            Action::Copy => {
                if let Some(text) = self.active_doc().and_then(|d| d.all_selected_text()) {
                    if let Some(qh) = self.qh_stored.clone() {
                        self.set_clipboard(&qh, text);
                    }
                }
            }
            Action::Cut => {
                if let Some(text) = self.active_doc().and_then(|d| d.all_selected_text()) {
                    if let Some(qh) = self.qh_stored.clone() {
                        self.set_clipboard(&qh, text);
                    }
                    if let Some(d) = self.active_doc_mut() {
                        d.delete_selection();
                    }
                    self.backup_due = true;
                }
            }
            Action::Paste => {
                let text = match self.conn_stored.clone() {
                    Some(conn) => self.clipboard_text(&conn),
                    None => None,
                };
                if let Some(text) = text {
                    if let Some(d) = self.active_doc_mut() {
                        d.paste_multi(&text);
                    }
                }
                self.pending_ensure = true;
                self.backup_due = true;
            }
            Action::SelectAll => {
                if let Some(d) = self.active_doc_mut() {
                    d.select_all();
                }
            }
            Action::Find => self.open_find(false),
            Action::Replace => self.open_find(true),
            Action::RunFindInFiles => {
                let query = self.find.query.clone();
                if !query.is_empty() {
                    let dir = if self.find.dir.is_empty() {
                        self.active_doc()
                            .and_then(|d| d.path.as_ref())
                            .and_then(|p| p.parent().map(|x| x.to_path_buf()))
                            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
                    } else {
                        PathBuf::from(&self.find.dir)
                    };
                    let opts = waypad_core::SearchOptions {
                        match_case: self.find.match_case,
                        whole_word: self.find.whole_word,
                        ..Default::default()
                    };
                    self.find.hits = waypad_core::find_in_files(&dir, &query, &opts);
                    self.find.hits_scroll = 0.0;
                    self.find.dir = dir.display().to_string();
                    self.status_msg = Some(format!(
                        "{} hit(s) in {}",
                        self.find.hits.len(),
                        dir.display()
                    ));
                }
            }
            Action::OpenHit(i) => {
                if let Some(hit) = self.find.hits.get(i).cloned() {
                    self.open_path(&hit.path);
                    let qlen = self.find.query.chars().count();
                    if let Some(doc) = self.active_doc_mut() {
                        let lo = doc.buffer.clamp(Pos::new(hit.line, hit.col));
                        let hi = doc.buffer.clamp(Pos::new(hit.line, hit.col + qlen));
                        doc.anchor = Some(lo);
                        doc.caret = hi;
                    }
                    self.pending_ensure = true;
                }
            }
            Action::FindNext => self.find_next(false),
            Action::FindPrev => self.find_next(true),
            Action::ReplaceOne => self.replace_one(),
            Action::ReplaceAll => self.replace_all(),
            Action::ReplaceAllDocs => self.replace_all_everywhere(),
            Action::CloseFind => {
                self.find.open = false;
                self.ui.focus = None;
            }
            Action::Goto => self.goto_dialog(),
            Action::SplitRow => self.split_pane(SplitDir::Row),
            Action::SplitColumn => self.split_pane(SplitDir::Column),
            Action::ClosePane => self.merge_pane(),
            Action::MoveTabOther => self.move_tab_to_other(),
            Action::MirrorToOtherView => {
                let tab = self.panes[self.active_pane].active;
                self.mirror_tab_from(self.active_pane, tab);
            }
            Action::MirrorTabAt(p, t) => self.mirror_tab_from(p, t),
            Action::NextTab => self.cycle_tab(1),
            Action::PrevTab => self.cycle_tab(-1),
            Action::ToggleLineNumbers => {
                self.settings.show_line_numbers = !self.settings.show_line_numbers;
                self.session_dirty = true;
            }
            Action::ToggleWordWrap => {
                self.settings.word_wrap = !self.settings.word_wrap;
                self.session_dirty = true;
                self.pending_ensure = true;
            }
            Action::ToggleIndentGuides => {
                self.settings.show_indent_guides = !self.settings.show_indent_guides;
                self.session_dirty = true;
            }
            Action::ToggleWhitespace => {
                self.settings.show_whitespace = !self.settings.show_whitespace;
                self.session_dirty = true;
            }
            Action::SetTabWidth(n) => {
                self.settings.tab_width = n.clamp(1, 16);
                self.session_dirty = true;
                self.pending_ensure = true;
            }
            Action::ToggleTheme => {
                self.settings.dark_theme = !self.settings.dark_theme;
                self.session_dirty = true;
            }
            Action::ToggleLsp => {
                self.settings.lsp_enabled = !self.settings.lsp_enabled;
                self.session_dirty = true;
                if !self.settings.lsp_enabled {
                    self.lsp.shutdown_all();
                    self.lsp_hover = None;
                    self.lsp_dwell_pos = None;
                }
                self.mark_dirty();
            }
            Action::GotoDefinition => self.lsp_request_definition(),
            Action::ShowHover => self.lsp_request_hover_at_caret(),
            Action::FindReferences => self.lsp_request_references(),
            Action::ZoomIn => {
                self.settings.font_size = (self.settings.font_size + 1.0).min(32.0);
                self.session_dirty = true;
            }
            Action::ZoomOut => {
                self.settings.font_size = (self.settings.font_size - 1.0).max(8.0);
                self.session_dirty = true;
            }
            Action::ResetZoom => {
                self.settings.font_size = 13.0;
                self.session_dirty = true;
            }
            Action::SidebarFontIn => {
                self.settings.sidebar_font_size = (self.settings.sidebar_font_size + 1.0).min(24.0);
                self.session_dirty = true;
            }
            Action::SidebarFontOut => {
                self.settings.sidebar_font_size = (self.settings.sidebar_font_size - 1.0).max(8.0);
                self.session_dirty = true;
            }
            Action::SidebarFontReset => {
                self.settings.sidebar_font_size = 12.0;
                self.session_dirty = true;
            }
            Action::About => {
                self.dialog = Some(Dialog::About);
            }
            Action::OpenRecent(i) => {
                if let Some(p) = self.recent_files.get(i).cloned() {
                    let path = PathBuf::from(&p);
                    if path.is_file() {
                        self.open_path(&path);
                    } else {
                        self.recent_files.remove(i);
                        self.session_dirty = true;
                        self.dialog = Some(Dialog::Message {
                            title: "File not found".into(),
                            text: p,
                        });
                    }
                }
            }
            Action::ReopenClosedTab => {
                if let Some(tab) = self.closed_tabs.pop() {
                    let pane = &mut self.panes[self.active_pane];
                    pane.tabs.push(tab);
                    pane.active = pane.tabs.len() - 1;
                    self.pending_ensure = true;
                    self.session_dirty = true;
                    self.backup_due = true;
                }
            }
            Action::DocStats => {
                if let Some(doc) = self.active_doc() {
                    let st = doc.stats();
                    self.dialog = Some(Dialog::Message {
                        title: "Document Statistics".into(),
                        text: format!(
                            "Lines: {}\nWords: {}\nCharacters: {}\nCharacters (no spaces): {}\n\nEncoding: {}   Line endings: {}",
                            st.lines,
                            st.words,
                            st.chars,
                            st.chars_no_spaces,
                            doc.encoding.label(),
                            doc.line_ending.label()
                        ),
                    });
                }
            }
            Action::SaveCopy => {
                let (pi, ti) = (self.active_pane, self.panes[self.active_pane].active);
                self.open_save_dialog(pi, ti, FileMode::SaveCopy);
            }
            Action::SaveAll => {
                let mut saved = 0;
                for pi in 0..self.panes.len() {
                    for ti in 0..self.panes[pi].tabs.len() {
                        let t = &self.panes[pi].tabs[ti];
                        if t.doc(&self.docs).path.is_some()
                            && t.doc(&self.docs).dirty
                            && !t.doc(&self.docs).readonly
                        {
                            if self.save_tab(pi, ti) {
                                saved += 1;
                            }
                        }
                    }
                }
                self.status_msg = Some(format!("Saved {saved} tab(s)"));
            }
            Action::NextPane | Action::PrevPane => {
                let forward = matches!(action, Action::NextPane);
                let leaves: Vec<usize> = self.layout.leaves();
                if !leaves.is_empty() {
                    self.active_pane = next_pane(&leaves, self.active_pane, forward);
                }
                self.pending_ensure = true;
            }
            Action::Reload => {
                let (pi, ti) = (self.active_pane, self.panes[self.active_pane].active);
                let dirty = self
                    .panes
                    .get(pi)
                    .and_then(|p| p.tabs.get(ti))
                    .map(|t| t.doc(&self.docs).dirty)
                    .unwrap_or(false);
                if dirty {
                    let title = self.panes[pi].tabs[ti].doc(&self.docs).title();
                    self.dialog = Some(Dialog::ConfirmReload {
                        pane: pi,
                        tab: ti,
                        title,
                    });
                } else {
                    self.reload_tab(pi, ti);
                }
            }
            Action::CloseOthers(p, t) => {
                self.active_pane = p.min(self.panes.len().saturating_sub(1));
                self.request_bulk_close(Some((p, t)));
            }
            Action::CloseAllTabs => self.request_bulk_close(None),
            Action::MoveTabFrom(p, t) => self.move_tab_from(p, t),
            Action::CopyPath(p, t) => {
                let text = self.panes.get(p).and_then(|x| x.tabs.get(t)).map(|tab| {
                    tab.doc(&self.docs)
                        .path
                        .as_ref()
                        .map(|x| x.display().to_string())
                        .unwrap_or_else(|| tab.doc(&self.docs).title())
                });
                if let (Some(text), Some(qh)) = (text, self.qh_stored.clone()) {
                    self.set_clipboard(&qh, text);
                }
            }
            Action::SetLanguage(l) => {
                if let Some(pane) = self.panes.get_mut(self.active_pane) {
                    let i = pane.active;
                    if let Some(tab) = pane.tabs.get_mut(i) {
                        tab.lang = l;
                    }
                }
                self.session_dirty = true;
            }
            Action::ReorderTab(p, from, to) => {
                if p < self.panes.len() {
                    let pane = &mut self.panes[p];
                    if from < pane.tabs.len() && to < pane.tabs.len() {
                        let tab = pane.tabs.remove(from);
                        pane.tabs.insert(to, tab);
                        pane.active = to;
                        if let Some(d) = self.tab_drag.as_mut() {
                            if d.0 == p {
                                d.1 = to;
                            }
                        }
                        self.session_dirty = true;
                    }
                }
            }
            Action::ActivateTab(p, t) => {
                if p < self.panes.len() && t < self.panes[p].tabs.len() {
                    self.panes[p].active = t;
                    self.active_pane = p;
                    self.pending_ensure = true;
                    self.session_dirty = true;
                }
            }
            Action::ToggleComment => {
                let lang = self
                    .panes
                    .get(self.active_pane)
                    .and_then(|p| p.tabs.get(p.active))
                    .map(|t| {
                        t.lang.unwrap_or_else(|| {
                            crate::syntax::detect(t.doc(&self.docs).path.as_deref())
                        })
                    });
                match lang.and_then(crate::syntax::line_comment) {
                    Some(prefix) => {
                        if let Some(d) = self.active_doc_mut() {
                            d.toggle_comment(prefix);
                        }
                        self.backup_due = true;
                    }
                    None => {
                        self.status_msg = Some("No line comment for this language".into());
                    }
                }
            }
            Action::GotoBracket => {
                if let Some(doc) = self.active_doc_mut() {
                    let caret = doc.caret;
                    if let Some((a, b)) = editor::bracket_pair(doc, caret) {
                        let prev = doc.buffer.prev_pos(caret);
                        let target = if a == caret || a == prev { b } else { a };
                        doc.set_caret(target, false);
                    }
                }
                self.pending_ensure = true;
            }
            Action::JoinLines => {
                if let Some(d) = self.active_doc_mut() {
                    d.join_lines();
                }
                self.backup_due = true;
            }
            Action::RemoveEmptyLines => {
                if let Some(d) = self.active_doc_mut() {
                    d.remove_empty_lines();
                }
                self.backup_due = true;
            }
            Action::RemoveDuplicateLines => {
                if let Some(d) = self.active_doc_mut() {
                    d.remove_duplicate_lines();
                }
                self.backup_due = true;
            }
            Action::SortAsc => {
                if let Some(d) = self.active_doc_mut() {
                    d.sort_lines(true);
                }
                self.backup_due = true;
            }
            Action::SortDesc => {
                if let Some(d) = self.active_doc_mut() {
                    d.sort_lines(false);
                }
                self.backup_due = true;
            }
            Action::IndentToTabs => {
                let tw = self.settings.tab_width;
                if let Some(d) = self.active_doc_mut() {
                    d.convert_indentation(tw, true);
                }
                self.backup_due = true;
            }
            Action::IndentToSpaces => {
                let tw = self.settings.tab_width;
                if let Some(d) = self.active_doc_mut() {
                    d.convert_indentation(tw, false);
                }
                self.backup_due = true;
            }
            Action::TrimWhitespace => {
                if let Some(d) = self.active_doc_mut() {
                    d.trim_trailing_whitespace();
                }
                self.backup_due = true;
            }
            Action::InsertDateTime => {
                if let Some(d) = self.active_doc_mut() {
                    d.insert(&local_stamp());
                }
                self.backup_due = true;
            }
            Action::ToggleBookmark => {
                let (pi, ti) = (self.active_pane, self.panes[self.active_pane].active);
                if let Some(tab) = self.panes.get_mut(pi).and_then(|p| p.tabs.get_mut(ti)) {
                    let line = tab.doc(&self.docs).caret.line;
                    if !tab.bookmarks.remove(&line) {
                        tab.bookmarks.insert(line);
                    }
                }
            }
            Action::NextBookmark | Action::PrevBookmark => {
                let forward = matches!(action, Action::NextBookmark);
                let (pi, ti) = (self.active_pane, self.panes[self.active_pane].active);
                let mut target = None;
                if let Some(tab) = self.panes.get_mut(pi).and_then(|p| p.tabs.get_mut(ti)) {
                    let line = tab.doc(&self.docs).caret.line;
                    if let Some(t) = next_bookmark(&tab.bookmarks, line, forward) {
                        tab.doc_mut(&mut self.docs).set_caret(Pos::new(t, 0), false);
                        target = Some(t);
                    }
                }
                if target.is_some() {
                    self.pending_ensure = true;
                }
            }
            Action::NextOccurrence => {
                if let Some(d) = self.active_doc_mut() {
                    d.add_next_occurrence();
                }
                self.pending_ensure = true;
            }
            Action::DuplicateLine => {
                if let Some(d) = self.active_doc_mut() {
                    d.duplicate_line();
                }
                self.pending_ensure = true;
                self.backup_due = true;
            }
            Action::DeleteLine => {
                if let Some(d) = self.active_doc_mut() {
                    d.delete_lines();
                }
                self.pending_ensure = true;
                self.backup_due = true;
            }
            Action::MoveLineUp => {
                if let Some(d) = self.active_doc_mut() {
                    d.move_line(true);
                }
                self.pending_ensure = true;
                self.backup_due = true;
            }
            Action::MoveLineDown => {
                if let Some(d) = self.active_doc_mut() {
                    d.move_line(false);
                }
                self.pending_ensure = true;
                self.backup_due = true;
            }
            Action::UpperCase => {
                if let Some(d) = self.active_doc_mut() {
                    d.transform_case(waypad_core::CaseMode::Upper);
                }
                self.backup_due = true;
            }
            Action::LowerCase => {
                if let Some(d) = self.active_doc_mut() {
                    d.transform_case(waypad_core::CaseMode::Lower);
                }
                self.backup_due = true;
            }
            Action::SetLineEnding(le) => {
                if let Some(d) = self.active_doc_mut() {
                    d.set_line_ending(le);
                }
                self.backup_due = true;
                self.session_dirty = true;
            }
            Action::SetEncoding(enc) => {
                let ok = self.active_doc_mut().is_some_and(|d| d.set_encoding(enc));
                if ok {
                    self.backup_due = true;
                    self.session_dirty = true;
                } else if enc == waypad_core::Encoding::Latin1 {
                    self.dialog = Some(Dialog::Message {
                        title: "Cannot convert to Latin-1".into(),
                        text: "This buffer contains characters outside ISO-8859-1;\nconverting would lose text.".into(),
                    });
                }
            }
        }
        self.mark_dirty();
    }

    // ---- find / replace ----

    fn find_next(&mut self, backwards: bool) {
        let query = self.find.query.clone();
        if query.is_empty() {
            return;
        }
        let case = self.find.match_case;
        let whole = self.find.whole_word;
        let Some(from) = self
            .active_doc()
            .map(|d| match (backwards, d.selection_range()) {
                (true, Some((lo, _))) => lo,
                (false, Some((_, hi))) => hi,
                _ => d.caret,
            })
        else {
            return;
        };
        let found = self
            .active_doc()
            .and_then(|d| waypad_core::search::find(d, &query, case, whole, from, backwards));
        if let Some((lo, hi)) = found {
            if let Some(doc) = self.active_doc_mut() {
                doc.anchor = Some(lo);
                doc.caret = hi;
            }
        }
        self.pending_ensure = true;
    }

    fn replace_one(&mut self) {
        let query = self.find.query.clone();
        let replacement = self.find.replacement.clone();
        if query.is_empty() {
            return;
        }
        let case = self.find.match_case;
        let whole = self.find.whole_word;
        let sel = self.active_doc().and_then(|d| {
            let (lo, hi) = d.selection_range()?;
            let text = d.buffer.slice(lo, hi);
            let boundaries_ok = !whole
                || (!(lo.col > 0 && d.buffer.is_word_char_at(Pos::new(lo.line, lo.col - 1)))
                    && !d.buffer.is_word_char_at(hi));
            Some((lo, hi, text, boundaries_ok))
        });
        if let Some((lo, hi, sel, boundaries_ok)) = sel {
            if boundaries_ok && text_matches(&sel, &query, case) {
                if let Some(doc) = self.active_doc_mut() {
                    doc.replace_range(lo, hi, &replacement);
                }
                self.backup_due = true;
            }
        }
        self.find_next(false);
    }

    fn replace_all(&mut self) {
        let query = self.find.query.clone();
        let replacement = self.find.replacement.clone();
        if query.is_empty() {
            return;
        }
        let case = self.find.match_case;
        let whole = self.find.whole_word;
        let Some(count) = self
            .active_doc_mut()
            .map(|doc| replace_all_in_doc(doc, &query, &replacement, case, whole))
        else {
            return;
        };
        self.status_msg = Some(format!("Replaced {count} occurrence(s)"));
        self.backup_due = true;
        self.pending_ensure = true;
    }

    fn replace_all_everywhere(&mut self) {
        let query = self.find.query.clone();
        let replacement = self.find.replacement.clone();
        if query.is_empty() {
            self.open_find(true);
            self.status_msg = Some("Enter a query to replace".into());
            return;
        }
        let case = self.find.match_case;
        let whole = self.find.whole_word;
        let mut count = 0usize;
        // Mirrored tabs share one document: replacing per view would
        // rewrite the already-replaced text a second time.
        let mut seen: HashSet<DocId> = HashSet::new();
        for pane in &mut self.panes {
            for tab in &mut pane.tabs {
                if !seen.insert(tab.doc_id) {
                    continue;
                }
                count += replace_all_in_doc(
                    tab.doc_mut(&mut self.docs),
                    &query,
                    &replacement,
                    case,
                    whole,
                );
            }
        }
        self.status_msg = Some(format!("Replaced {count} occurrence(s) in all tabs"));
        self.backup_due = true;
        self.session_dirty = true;
    }

    // ---- persistence ----

    pub fn session_snapshot(&self) -> Session {
        // Documents are resolved through `tab_doc` (the migration's
        // single lookup point), not by touching `Tab.doc` directly.
        let mut panes = Vec::with_capacity(self.panes.len());
        for pi in 0..self.panes.len() {
            let pane = &self.panes[pi];
            let mut tabs = Vec::with_capacity(pane.tabs.len());
            for ti in 0..pane.tabs.len() {
                let Some(doc) = self.tab_doc(pi, ti) else {
                    continue;
                };
                let t = &pane.tabs[ti];
                tabs.push(TabSession {
                    id: doc.id.clone(),
                    path: doc.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
                    title: doc.untitled_title.clone(),
                    dirty: doc.dirty,
                    backup: t.backup.clone(),
                    caret: (doc.caret.line, doc.caret.col),
                    anchor: doc.anchor.map(|a| (a.line, a.col)),
                    scroll: t.scroll,
                    scroll_x: t.scroll_x,
                    line_ending: le_str(doc.line_ending).to_string(),
                    encoding: doc.encoding.key().to_string(),
                    language: t.lang.map(|l| l.key().to_string()).unwrap_or_default(),
                    readonly: doc.readonly,
                    bom: doc.bom,
                });
            }
            panes.push(PaneSession {
                tabs,
                active: pane.active,
            });
        }
        Session {
            version: SESSION_VERSION,
            window: WindowSession {
                width: self.normal_size.0,
                height: self.normal_size.1,
                maximized: self.toplevel_maximized,
                session_id: self.session_id.clone(),
            },
            layout: self.layout.clone(),
            panes,
            active_pane: self.active_pane,
            settings: self.settings.clone(),
            untitled_counter: self.untitled_counter,
            recent_files: self.recent_files.clone(),
            sidebar: self.sidebar.as_ref().map(sidebar_to_state),
        }
    }

    /// This window's state as a slot file (extra windows only).
    pub fn window_state_snapshot(&self) -> WindowState {
        WindowState::from_session(self.effective_window_id(), &self.session_snapshot())
    }

    fn save_window_slot(&mut self) {
        if !self.persist_enabled {
            return;
        }
        let state = self.window_state_snapshot();
        let _ = self.store.save_window_state(&state);
    }

    /// Write pending backups + the session/slot file (debounced from
    /// the event loop; also called on structural changes and exit).
    pub fn autosave(&mut self) {
        if !self.persist_enabled {
            self.backup_due = false;
            self.session_dirty = false;
            return;
        }
        if !self.backup_due && !self.session_dirty {
            self.last_autosave = Instant::now();
            return;
        }
        let mut keep = HashSet::new();
        sync_tab_backups(&mut self.panes, &self.docs, &self.store, true, &mut keep);
        if self.window_id.is_some() {
            self.save_window_slot();
        } else {
            let snapshot = self.session_snapshot();
            let _ = self.store.save_session(&snapshot);
        }
        self.backup_due = false;
        self.session_dirty = false;
        self.last_autosave = Instant::now();
    }

    /// Final persistence on exit: every dirty buffer is backed up,
    /// the session/slot is written, then unreferenced backups are
    /// removed (primary window only: slot windows share the backup
    /// dir, so their files are never cleaned by a sibling). When
    /// the window was closed individually (`close_discards_state`),
    /// its saved state is deleted instead (see
    /// `discard_window_state`).
    /// Backup files belonging to this window's dirty buffers (by
    /// recorded name and by deterministic id-derived name).
    fn own_backup_names(&self) -> HashSet<String> {
        let mut names = HashSet::new();
        for pane in &self.panes {
            for tab in &pane.tabs {
                let doc = tab.doc(&self.docs);
                if doc.dirty {
                    names.insert(Store::backup_name(&doc.id));
                }
                if let Some(b) = &tab.backup {
                    names.insert(b.clone());
                }
            }
        }
        names
    }

    /// Close-without-restore: delete this window's persisted state
    /// (slot file or `session.json`, plus its backups) so the next
    /// launch does not bring it back. Sibling windows and their
    /// backups/slots are untouched. A crash (no shutdown) keeps the
    /// state, as before.
    fn discard_window_state(&mut self) {
        let backups = self.own_backup_names();
        self.discard_compositor_session = true;
        if self.window_id.is_some() {
            self.store.remove_window_state(self.effective_window_id());
        } else if self.session_lock.is_some() {
            let _ = std::fs::remove_file(self.store.paths().session_file());
            if let Some(id) = self.adopted_slot.clone() {
                // The adopted slot would otherwise be re-adopted (and
                // thus resurrected) by the next launch.
                self.store.remove_window_state(&id);
            }
            self.store.clear_window_pid("main");
        } else {
            // Ephemeral per-instance window: its whole namespace is
            // scratch state; deleting it discards dirty buffers too
            // (a crash leaves it in place for owner recovery).
            let _ = self.store.cleanup_instance();
            return;
        }
        for name in &backups {
            let _ = self.store.remove_backup(name);
        }
    }

    pub fn shutdown(&mut self) {
        // Language servers are not persistence: shut them down even
        // for ephemeral windows that skip the save below.
        self.lsp.shutdown_all();
        if !self.persist_enabled {
            return;
        }
        if self.close_discards_state && !self.only_running_window() {
            self.discard_window_state();
            return;
        }
        if self.window_id.is_some() {
            let mut keep: HashSet<String> = HashSet::new();
            sync_tab_backups(&mut self.panes, &self.docs, &self.store, false, &mut keep);
            self.save_window_slot();
            self.store.clear_window_pid(self.effective_window_id());
            return;
        }
        let mut keep: HashSet<String> = HashSet::new();
        sync_tab_backups(&mut self.panes, &self.docs, &self.store, false, &mut keep);
        let snapshot = self.session_snapshot();
        let _ = self.store.save_session(&snapshot);
        if self.session_lock.is_some() {
            // The adopted primary state now lives in session.json.
            if let Some(id) = self.adopted_slot.clone() {
                self.store.remove_window_state(&id);
            }
            if self.quit_all {
                // Siblings are saving their slots right now: let
                // them land before deciding which backups are dead.
                wait_for_sibling_pids(&self.store);
            }
            self.store.clear_window_pid("main");
            if any_slot_alive(&self.store) {
                // Siblings still running may write backups whose
                // slot reference has not landed yet; leave cleanup
                // to a later exit with no live siblings.
                return;
            }
            keep.extend(slot_referenced_backups(&self.store));
            self.store.cleanup_backups(&keep);
        } else {
            self.store.cleanup_backups(&keep);
            // Second (ephemeral) instance: its namespace is scratch.
            // Keep it when modified buffers are pending so the owner
            // can recover them on its next start.
            let any_dirty = self
                .panes
                .iter()
                .any(|p| p.tabs.iter().any(|t| t.doc(&self.docs).dirty));
            if !any_dirty {
                let _ = self.store.cleanup_instance();
            }
        }
    }

    // ---- drawing ----

    /// Paint the caret(s) on top of an already drawn frame. Full frames
    /// draw with the caret hidden and call this afterwards, so the
    /// caret band can be snapshotted clean; blink-only repaints restore
    /// that band and call this again.
    pub fn paint_caret_overlay(&self, ctx: &cairo::Context) {
        let pal = if self.settings.dark_theme {
            crate::ui::PALETTE_DARK
        } else {
            crate::ui::PALETTE_LIGHT
        };
        ctx.set_source_rgb(pal.text.0, pal.text.1, pal.text.2);
        for r in &self.ui.caret_rects {
            // The overlay is painted after everything else, so it
            // would draw over dropdown menus/context menus/dialogs
            // that the in-frame caret was correctly hidden under.
            // Skip carets covered by a blocking overlay registered
            // this frame (`block_press` rects).
            if self.ui.blocked(r.x + r.w / 2.0, r.y + r.h / 2.0) {
                continue;
            }
            // Matches the editor: a 1px bar inset by 1px vertically.
            ctx.rectangle(r.x, r.y + 1.0, 1.0, r.h - 2.0);
        }
        let _ = ctx.fill();
    }

    pub fn draw_frame(&mut self, ctx: &cairo::Context, w: f64, h: f64) {
        self.refresh_find_matches();
        let menus = self.build_menus();
        let style = EditorStyle {
            font_size: self.settings.font_size,
            tab_width: self.settings.tab_width,
            show_line_numbers: self.settings.show_line_numbers,
            word_wrap: self.settings.word_wrap,
            show_indent_guides: self.settings.show_indent_guides,
            show_whitespace: self.settings.show_whitespace,
        };
        let mut ui_state = std::mem::take(&mut self.ui);
        ui_state.palette = if self.settings.dark_theme {
            crate::ui::PALETTE_DARK
        } else {
            crate::ui::PALETTE_LIGHT
        };
        ui_state.font_size = self.settings.font_size;
        let mut actions: Vec<Action> = Vec::new();
        let mut dialog_action = DialogAction::None;
        let mut dialog_taken = self.dialog.take();
        {
            let mut ui = Ui::new(ctx, &mut ui_state);
            ui.begin_frame();
            ui.st.modal = dialog_taken.is_some();
            let win = Rect::new(0.0, 0.0, w, h);
            ui.fill(win, ui.st.palette.window);
            // No decoration object means the compositor gave us none.
            if self.toplevel_decoration.is_none() {
                self.csd_active = self.decoration_manager.is_none();
            }
            let title_h = if self.csd_active {
                self.draw_titlebar(&mut ui, w, h)
            } else {
                0.0
            };

            let find_h = if self.find.open {
                if self.find.replace || self.find.in_files {
                    66.0
                } else {
                    36.0
                }
            } else {
                0.0
            };
            let results_h = if self.find.open && self.find.in_files && !self.find.hits.is_empty() {
                160.0
            } else {
                0.0
            };
            let mut content = Rect::new(
                0.0,
                title_h + MENU_H + TOOLBAR_H,
                w,
                (h - title_h - MENU_H - TOOLBAR_H - STATUS_H - find_h - results_h).max(0.0),
            );

            // ---- folder sidebar ----
            // Reserves its column from the pane layout here; the panel
            // itself is drawn after the menu bar so an open menu
            // dropdown (which pre-blocks its rect) shields it.
            let mut sidebar_rect: Option<Rect> = None;
            if let Some(sb) = self.sidebar.as_ref().filter(|sb| sb.visible) {
                let sr = Rect::new(content.x, content.y, sb.width, content.h);
                content = Rect::new(
                    content.x + sb.width + 1.0,
                    content.y,
                    (content.w - sb.width - 1.0).max(0.0),
                    content.h,
                );
                sidebar_rect = Some(sr);
            }
            self.sidebar_rect = sidebar_rect;

            // ---- layout ----
            let mut rects = vec![Rect::default(); self.panes.len()];
            self.splitters.clear();
            layout_walk(
                &self.layout,
                content,
                &mut rects,
                &mut self.splitters,
                &mut Vec::new(),
            );
            for (i, pane) in self.panes.iter_mut().enumerate() {
                pane.rect = rects[i];
                pane.strip_rect = Rect::new(pane.rect.x, pane.rect.y, pane.rect.w, TAB_H);
                pane.editor_rect = Rect::new(
                    pane.rect.x,
                    pane.rect.y + TAB_H,
                    pane.rect.w,
                    (pane.rect.h - TAB_H).max(0.0),
                );
            }

            // ---- menu bar ----
            ui.menu_bar(0.0, title_h, w, &menus);
            ui.block_open_menu(&menus, title_h + MENU_H);
            // The context menu is drawn after the editor, so pre-block
            // its rect here too - otherwise a click on one of its items
            // is claimed by the editor underneath first.
            if let Some(m) = &self.ctx_menu {
                ui.block_press(ctx_menu_rect(m, w, h));
            }

            let mut open_path: Option<(std::path::PathBuf, bool)> = None;
            let mut toggle_dir: Option<std::path::PathBuf> = None;
            if let (Some(sb), Some(sr)) = (self.sidebar.as_mut(), sidebar_rect) {
                ui.fill(sr, ui.st.palette.panel);
                ui.fill(
                    Rect::new(sr.right() - 1.0, sr.y, 1.0, sr.h),
                    ui.st.palette.border,
                );
                // Resize edge (handled before the rows so a press on
                // the band resize-claims instead of row-clicking).
                let edge = sidebar_edge_rect(sr);
                if ui.hovered(edge) || self.sidebar_dragging {
                    ui.fill(edge, ui.st.palette.button_hover);
                    ui.fill(
                        Rect::new(sr.right() - 1.0, sr.y, 2.0, sr.h),
                        ui.st.palette.border_strong,
                    );
                }
                if let Some((px, py)) = ui.st.press {
                    if edge.contains(px, py)
                        && !ui.st.modal
                        && !ui.st.press_claimed
                        && !ui.st.blocked(px, py)
                    {
                        ui.st.press_claimed = true;
                        self.sidebar_dragging = true;
                    }
                }
                if self.sidebar_dragging && self.left_down {
                    // Keep the editor at least ~200px wide.
                    let max_w = (w - 200.0).max(140.0);
                    sb.width = (ui.st.pointer.0 - sr.x).clamp(120.0, max_w);
                }
                // Sidebar font is its own setting (12pt default,
                // 8..24 via View menu / Ctrl+Alt+=/-/0); header and
                // row heights scale with it (24/20px at the default).
                let sb_font = self.settings.sidebar_font_size.clamp(8.0, 24.0);
                let header_h = sb_font * 2.0;
                ui.text(
                    sr.x + 10.0,
                    ui.line_top(Rect::new(sr.x, sr.y, sr.w, header_h), sb_font),
                    &sb.root
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| sb.root.display().to_string()),
                    FontKind::SansBold,
                    sb_font,
                    ui.st.palette.text_dim,
                );
                let list = Rect::new(sr.x, sr.y + header_h, sr.w, (sr.h - header_h).max(0.0));
                let row_h = (sb_font * 5.0 / 3.0).max(sb_font + 4.0);
                let rows = (list.h / row_h).floor().max(1.0) as usize;
                let max_scroll = (sb.rows.len().saturating_sub(rows)) as f64 * row_h;
                if ui.hovered(list) && ui.st.wheel != 0 {
                    sb.scroll =
                        (sb.scroll + ui.st.wheel as f64 * row_h * 3.0).clamp(0.0, max_scroll);
                }
                sb.scroll = sb.scroll.clamp(0.0, max_scroll);
                ui.ctx.save();
                ui.ctx.rectangle(list.x, list.y, list.w, list.h);
                let _ = ui.ctx.clip();
                let first = (sb.scroll / row_h) as usize;
                for i in first..sb.rows.len().min(first + rows + 1) {
                    let row = sb.rows[i].clone();
                    let ry = list.y + i as f64 * row_h - sb.scroll;
                    let rr = Rect::new(list.x + 4.0, ry, list.w - 8.0, row_h);
                    if ui.hovered(rr) {
                        ui.fill_rrect(rr, 3.0, ui.st.palette.button_hover);
                    }
                    let indent = 10.0 + row.depth as f64 * 14.0;
                    if row.is_dir {
                        let open = sb.expanded.contains(&row.path);
                        let cx = indent + 3.0;
                        let cy = rr.y + rr.h / 2.0;
                        ui.ctx.set_source_rgb(
                            ui.st.palette.text_dim.0,
                            ui.st.palette.text_dim.1,
                            ui.st.palette.text_dim.2,
                        );
                        if open {
                            ui.ctx.move_to(cx - 3.0, cy - 2.0);
                            ui.ctx.line_to(cx + 3.0, cy - 2.0);
                            ui.ctx.line_to(cx, cy + 3.0);
                        } else {
                            ui.ctx.move_to(cx - 2.0, cy - 3.0);
                            ui.ctx.line_to(cx + 3.0, cy);
                            ui.ctx.line_to(cx - 2.0, cy + 3.0);
                        }
                        ui.ctx.close_path();
                        let _ = ui.ctx.fill();
                    }
                    ui.text(
                        indent + 12.0,
                        ui.line_top(rr, sb_font),
                        &row.name,
                        FontKind::Sans,
                        sb_font,
                        if row.is_dir {
                            ui.st.palette.text
                        } else {
                            ui.st.palette.text_dim
                        },
                    );
                    if ui.pressed(&format!("sb-row-{i}"), rr) {
                        // Applied after the loop: toggling mutates
                        // `rows` while it is still being indexed.
                        if row.is_dir {
                            toggle_dir = Some(row.path);
                        } else {
                            // self.press_double, not ui.st.press_double:
                            // the UiState copy is filled after the
                            // sidebar draws.
                            open_path = Some((row.path, self.press_double));
                        }
                    }
                }
                let _ = ui.ctx.restore();
            }
            if let Some(d) = toggle_dir {
                if let Some(sb) = self.sidebar.as_mut() {
                    sb.toggle(&d);
                }
                // Applied after this frame was drawn: present the new
                // tree immediately instead of waiting for the release.
                self.mark_dirty();
            }
            if let Some((p, double)) = open_path {
                // Single click = preview (reused), double = permanent.
                self.open_path_as(&p, !double);
                self.mark_dirty();
            }

            // ---- toolbar ----
            let tool_hint = self.draw_toolbar(&mut ui, w, title_h, &mut actions);

            let modal = dialog_taken.is_some();
            // A modal dialog owns the wheel: the editor underneath must
            // not consume it before the dialog draws.
            let wheel_saved = (ui.st.wheel, ui.st.wheel_x);
            if modal {
                ui.st.wheel = 0;
                ui.st.wheel_x = 0;
            }
            let press_double = std::mem::take(&mut self.press_double);
            // The dialog (drawn later this frame) reads the double
            // state from UiState, like press_claimed.
            ui.st.press_double = press_double;
            let mut selecting = self.selecting;
            let mut pending = self.pending_ensure;
            let mut sb_drag = self.sb_drag;
            let mut column_drag = self.column_drag;
            let mut tab_drag = self.tab_drag;
            let mut hint: Option<(String, Rect)> = None;
            let active_pane = self.active_pane;
            let blink = self.blink_visible;
            let shift = self.shift_down;
            let left_down = self.left_down;
            let find_matches = &self.find_matches;
            {
                let mut fcx = FrameCtx {
                    actions: &mut actions,
                    selecting: &mut selecting,
                    pending_ensure: &mut pending,
                    sb_drag: &mut sb_drag,
                    ctx_menu: &mut self.ctx_menu,
                    press_double,
                    shift,
                    ctrl: self.ctrl_down,
                    alt: self.alt_down,
                    left_down,
                    middle_down: self.middle_down,
                    column: &mut column_drag,
                    tab_drag: &mut tab_drag,
                    hint: &mut hint,
                    blink,
                    active_pane,
                    modal,
                    multi_pane: self.panes.len() > 1,
                };
                let shared = live_shared_docs(&self.panes);
                for pi in 0..self.panes.len() {
                    draw_pane(
                        &mut ui,
                        &mut self.panes[pi],
                        pi,
                        &style,
                        find_matches,
                        &mut fcx,
                        &mut self.docs,
                        &self.lsp,
                        &shared,
                    );
                }
            }
            self.selecting = selecting;
            self.pending_ensure = pending;
            self.sb_drag = sb_drag;
            self.column_drag = column_drag;
            self.tab_drag = tab_drag;
            let tab_hint = hint;
            if ui.st.release.is_some() {
                self.tab_drag = None;
                self.sidebar_dragging = false;
            }
            if ui.st.release.is_some() {
                self.selecting = None;
            }

            // ---- splitters ----
            let splitters = std::mem::take(&mut self.splitters);
            for sp in &splitters {
                let hovered = ui.hovered(sp.rect);
                let dragging = self.dragging_split.as_ref() == Some(&sp.path);
                if hovered || dragging {
                    ui.fill(sp.rect, ui.st.palette.button_hover);
                }
                let grip = match sp.dir {
                    SplitDir::Row => Rect::new(
                        sp.rect.x + sp.rect.w / 2.0 - 1.0,
                        sp.rect.y + 24.0,
                        2.0,
                        (sp.rect.h - 48.0).max(0.0),
                    ),
                    SplitDir::Column => Rect::new(
                        sp.rect.x + 24.0,
                        sp.rect.y + sp.rect.h / 2.0 - 1.0,
                        (sp.rect.w - 48.0).max(0.0),
                        2.0,
                    ),
                };
                ui.fill_rrect(grip, 1.0, ui.st.palette.border_strong);
                if let Some((px, py)) = ui.st.press {
                    if sp.rect.contains(px, py)
                        && !ui.st.press_claimed
                        && !ui.st.modal
                        && !ui.st.blocked(px, py)
                    {
                        ui.st.press_claimed = true;
                        self.dragging_split = Some(sp.path.clone());
                    }
                }
                if dragging && self.left_down {
                    let (px, py) = ui.st.pointer;
                    let ratio = match sp.dir {
                        SplitDir::Row => (px - sp.area.x) / sp.area.w.max(1.0),
                        SplitDir::Column => (py - sp.area.y) / sp.area.h.max(1.0),
                    };
                    self.layout.set_ratio(&sp.path, ratio);
                }
            }
            self.splitters = splitters;

            // ---- find bar + results ----
            if results_h > 0.0 {
                let rr = Rect::new(0.0, content.bottom(), w, results_h);
                let mut find = std::mem::take(&mut self.find);
                draw_find_results(&mut ui, &mut find, rr, &mut actions);
                self.find = find;
            }
            if self.find.open {
                let fr = Rect::new(0.0, content.bottom() + results_h, w, find_h);
                let count = self.find_matches.len();
                let mut find = std::mem::take(&mut self.find);
                draw_find_bar(&mut ui, &mut find, fr, &mut actions, count);
                self.find = find;
            }

            // LSP hover dwell (may queue a hover request this frame).
            self.lsp_hover_dwell(&ui);

            // ---- status bar ----
            draw_status_bar(&mut ui, self, Rect::new(0.0, h - STATUS_H, w, STATUS_H));
            // Tooltip above everything except menus/dialogs.
            if let Some((label, br)) = tab_hint.or(tool_hint) {
                draw_tooltip(&mut ui, &label, br);
            }
            // LSP hover popup, above the tooltip layer.
            if let Some((text, ax, ay, until)) = &self.lsp_hover {
                if Instant::now() < *until {
                    draw_lsp_hover(&mut ui, text, *ax, *ay, w, h);
                }
            }
            if let Some(msg) = &self.status_msg {
                let mw = ui.measure(msg, FontKind::Sans, 12.0);
                ui.text(
                    w - mw - 90.0,
                    ui.line_top(Rect::new(0.0, h - STATUS_H, w, STATUS_H), 12.0),
                    msg,
                    FontKind::Sans,
                    12.0,
                    ui.st.palette.text_dim,
                );
            }

            // ---- menu dropdown ----
            if let Some(hit) = ui.menu_dropdown(&menus, title_h + MENU_H) {
                if let Some(a) = menu_action(&hit.path) {
                    actions.push(a);
                } else if hit.path.len() == 3
                    && hit.path[0] == "File"
                    && hit.path[1] == "Recent Files"
                {
                    // Recent entries are indexed by their label prefix.
                    if let Some(idx) = hit.path[2]
                        .split_whitespace()
                        .next()
                        .and_then(|n| n.parse::<usize>().ok())
                    {
                        actions.push(Action::OpenRecent(idx));
                    }
                } else if hit.path.len() == 3 && hit.path[0] == "View" && hit.path[1] == "Language"
                {
                    let name = &hit.path[2];
                    if name == "Auto Detect" {
                        actions.push(Action::SetLanguage(None));
                    } else if let Some(l) = crate::syntax::ALL.iter().find(|l| l.name() == name) {
                        actions.push(Action::SetLanguage(Some(*l)));
                    }
                }
            }
            // A press outside the menu bar and the open dropdown
            // closes the menu, even when a widget underneath (editor,
            // toolbar, tabs) claimed the press first.
            if ui.st.open_menu.is_some() {
                if let Some((px, py)) = ui.st.press {
                    let in_bar = py >= title_h && py <= title_h + MENU_H;
                    let in_dropdown = ui.st.block_rects.iter().any(|r| r.contains(px, py));
                    if !in_bar && !in_dropdown {
                        ui.st.open_menu = None;
                        ui.st.open_submenu = None;
                        ui.st.menu_sel = None;
                    }
                }
            }

            // ---- context menu ----
            {
                let mut ctx = self.ctx_menu.take();
                draw_ctx_menu(&mut ui, &mut ctx, &mut actions, w, h);
                self.ctx_menu = ctx;
            }

            // ---- dialog ----
            if let Some(dlg) = dialog_taken.as_mut() {
                // Give the wheel back for the dialog's own widgets.
                ui.st.wheel = wheel_saved.0;
                ui.st.wheel_x = wheel_saved.1;
                ui.st.modal = false;
                dialog_action = draw_dialog(&mut ui, dlg, w, h);
                ui.dialog_end();
                ui.st.modal = true;
            }

            ui.end_frame();
        }
        self.ui = ui_state;
        // Service clipboard requests queued by text fields.
        if let Some(id) = self.ui.paste_request.take() {
            if let Some(conn) = self.conn_stored.clone() {
                if let Some(text) = self.clipboard_text(&conn) {
                    self.ui.pending_paste = Some((id, text));
                    self.mark_dirty();
                }
            }
        }
        if let Some(text) = self.ui.clipboard_out.take() {
            if let Some(qh) = self.qh_stored.clone() {
                self.set_clipboard(&qh, text);
            }
        }
        let dialog_acted = !matches!(dialog_action, DialogAction::None);
        self.dialog = match dialog_action {
            DialogAction::None => self.dialog.take().or(dialog_taken),
            DialogAction::Close => {
                self.ui.focus = None;
                self.pending_close_window_save = false;
                None
            }
            DialogAction::GoTo(text) => {
                self.ui.focus = None;
                self.goto_line(&text);
                None
            }
            DialogAction::SaveClose(p, t) => {
                self.ui.focus = None;
                if self.save_tab(p, t) {
                    self.close_tab_now(p, t);
                    None
                } else {
                    // Saving may have opened the file picker (or an
                    // error message): keep it, and close after saving.
                    if let Some(Dialog::FilePicker { close_after, .. }) = self.dialog.as_mut() {
                        *close_after = true;
                    }
                    self.dialog.take()
                }
            }
            DialogAction::DiscardClose(p, t) => {
                self.ui.focus = None;
                self.close_tab_now(p, t);
                None
            }
            DialogAction::DiscardBulk(keep) => {
                self.ui.focus = None;
                self.close_targets(keep);
                None
            }
            DialogAction::SaveCloseWindow => {
                self.ui.focus = None;
                self.save_all_and_close_window();
                // May have opened a Save-As picker or an error.
                self.dialog.take()
            }
            DialogAction::DiscardCloseWindow => {
                self.ui.focus = None;
                self.discard_close_window();
                None
            }
            DialogAction::Reload(p, t) => {
                self.ui.focus = None;
                self.reload_tab(p, t);
                None
            }
            DialogAction::ConvertEndings(p, t, le) => {
                self.ui.focus = None;
                if let Some(tab) = self.panes.get_mut(p).and_then(|x| x.tabs.get_mut(t)) {
                    tab.doc_mut(&mut self.docs).set_line_ending(le);
                }
                self.backup_due = true;
                self.session_dirty = true;
                None
            }
            DialogAction::FileChosen {
                path,
                mode,
                target,
                close_after,
            } => {
                self.ui.focus = None;
                self.complete_file_choice(path, mode, target, close_after);
                // Completion may have opened a dialog (error, mixed
                // line endings): keep it.
                self.dialog.take()
            }
        };
        // Dialog/menu actions execute after this frame was drawn, so
        // what they changed is not on screen yet. Re-mark dirty so
        // the next loop iteration presents it immediately instead of
        // waiting for the next input event (the perceived open lag).
        let acted = dialog_acted || !actions.is_empty();
        for a in actions {
            self.exec_action(a);
        }
        if acted {
            self.mark_dirty();
        }
        // Window title follows the active tab.
        let title = match self.active_doc() {
            Some(d) => {
                let mut t = d.title();
                if d.dirty {
                    t.push_str(" *");
                }
                format!("{t} - Waypad")
            }
            None => "Waypad".to_string(),
        };
        self.set_title(&title);
    }

    fn build_menus(&self) -> Vec<MenuDef> {
        let can_undo = self.active_doc().map(|d| d.can_undo()).unwrap_or(false);
        let can_redo = self.active_doc().map(|d| d.can_redo()).unwrap_or(false);
        let has_sel = self
            .active_doc()
            .map(|d| d.selection_range().is_some())
            .unwrap_or(false);
        let multi_pane = self.panes.len() > 1;
        vec![
            MenuDef {
                label: "File",
                items: {
                    let mut items = vec![
                        MenuItem::action("New", "Ctrl+N"),
                        MenuItem::action("New Window", "Ctrl+Shift+N"),
                        MenuItem::action("Close Window", "Ctrl+Shift+W"),
                        MenuItem::action("Open...", "Ctrl+O"),
                        MenuItem::action("Open Folder...", "Ctrl+K Ctrl+O"),
                        MenuItem::sep(),
                        MenuItem::action("Save", "Ctrl+S"),
                        MenuItem::action("Save As...", "Ctrl+Shift+S"),
                        MenuItem::action("Save All", ""),
                        MenuItem::action("Save a Copy...", ""),
                        MenuItem::action("Reload from Disk", ""),
                        MenuItem::sep(),
                        MenuItem::action("Close Tab", "Ctrl+W"),
                        MenuItem::action("Reopen Closed Tab", "Ctrl+Shift+T"),
                    ];
                    if !self.recent_files.is_empty() {
                        items.push(MenuItem::sep());
                        items.push(MenuItem::sub(
                            "Recent Files",
                            self.recent_files
                                .iter()
                                .enumerate()
                                .map(|(i, p)| {
                                    MenuItem::action(&format!("{i}  {}", short_path(p, 64)), "")
                                })
                                .collect(),
                        ));
                    }
                    items.push(MenuItem::sep());
                    items.push(MenuItem::action("Exit", "Ctrl+Q"));
                    items
                },
            },
            MenuDef {
                label: "Edit",
                items: vec![
                    MenuItem::action_enabled("Undo", "Ctrl+Z", can_undo),
                    MenuItem::action_enabled("Redo", "Ctrl+Y", can_redo),
                    MenuItem::sep(),
                    MenuItem::action_enabled("Cut", "Ctrl+X", has_sel),
                    MenuItem::action_enabled("Copy", "Ctrl+C", has_sel),
                    MenuItem::action("Paste", "Ctrl+V"),
                    MenuItem::action("Select All", "Ctrl+A"),
                    MenuItem::sep(),
                    MenuItem::action("Select Next Occurrence", "Ctrl+D"),
                    MenuItem::action("Duplicate Line", "Ctrl+Shift+D"),
                    MenuItem::action("Delete Line", "Ctrl+L"),
                    MenuItem::action("Move Line Up", "Ctrl+Shift+Up"),
                    MenuItem::action("Move Line Down", "Ctrl+Shift+Down"),
                    MenuItem::sep(),
                    MenuItem::action("Uppercase", ""),
                    MenuItem::action("Lowercase", ""),
                    MenuItem::sep(),
                    MenuItem::action("Toggle Comment", "Ctrl+/"),
                    MenuItem::sep(),
                    MenuItem::action("Join Lines", "Ctrl+J"),
                    MenuItem::action("Remove Empty Lines", ""),
                    MenuItem::action("Remove Duplicate Lines", ""),
                    MenuItem::action("Sort Lines Ascending", ""),
                    MenuItem::action("Sort Lines Descending", ""),
                    MenuItem::action("Trim Trailing Whitespace", ""),
                    MenuItem::action("Tabs to Spaces (Indent)", ""),
                    MenuItem::action("Spaces to Tabs (Indent)", ""),
                    MenuItem::sub(
                        "EOL Conversion",
                        vec![
                            MenuItem::action("Unix (LF)", ""),
                            MenuItem::action("Windows (CRLF)", ""),
                            MenuItem::action("Macintosh (CR)", ""),
                        ],
                    ),
                    MenuItem::sep(),
                    MenuItem::action("Insert Date/Time", "F5"),
                    MenuItem::sep(),
                    MenuItem::action("Document Statistics", ""),
                    MenuItem::sep(),
                    MenuItem::action("Find...", "Ctrl+F"),
                    MenuItem::action("Replace...", "Ctrl+H"),
                    MenuItem::action("Replace All in All Documents", ""),
                ],
            },
            // Navigation lives in its own menu (Sublime-style), kept
            // out of Edit: quick open, LSP jumps, line/bracket and
            // bookmark navigation.
            MenuDef {
                label: "Goto",
                items: vec![
                    MenuItem::action("Quick Open...", "Ctrl+P"),
                    MenuItem::action("Go to Definition", "F12"),
                    MenuItem::action("Find All References", "Shift+F12"),
                    MenuItem::action("Show Hover", ""),
                    MenuItem::sep(),
                    MenuItem::action("Go to Line...", "Ctrl+G"),
                    MenuItem::action("Go to Matching Bracket", "Ctrl+B"),
                    MenuItem::sep(),
                    MenuItem::action("Toggle Bookmark", "Ctrl+F2"),
                    MenuItem::action("Next Bookmark", "F2"),
                    MenuItem::action("Previous Bookmark", "Shift+F2"),
                ],
            },
            MenuDef {
                label: "View",
                items: vec![
                    MenuItem::action("Split Right", ""),
                    MenuItem::action("Split Down", ""),
                    MenuItem::action_enabled("Close Pane (merge)", "", multi_pane),
                    MenuItem::action("Show Sidebar", "Ctrl+K Ctrl+B"),
                    MenuItem::action("Next Pane", "F6"),
                    MenuItem::action("Previous Pane", "Shift+F6"),
                    MenuItem::sep(),
                    MenuItem::check_sc("Line Numbers", "", self.settings.show_line_numbers),
                    MenuItem::check_sc("Word Wrap", "", self.settings.word_wrap),
                    MenuItem::check_sc("Indent Guides", "", self.settings.show_indent_guides),
                    MenuItem::check_sc("Show Whitespace", "", self.settings.show_whitespace),
                    MenuItem::sub(
                        "Tab Width",
                        [2usize, 4, 8]
                            .into_iter()
                            .map(|n| MenuItem::radio(&format!("{n}"), self.settings.tab_width == n))
                            .collect(),
                    ),
                    MenuItem::check_sc("Dark Theme", "", self.settings.dark_theme),
                    MenuItem::check_sc("LSP", "", self.settings.lsp_enabled),
                    MenuItem::sub("Language", {
                        let cur = self
                            .panes
                            .get(self.active_pane)
                            .and_then(|p| p.tabs.get(p.active))
                            .and_then(|t| t.lang);
                        let mut items = vec![MenuItem::check("Auto Detect", cur.is_none())];
                        for l in crate::syntax::ALL {
                            items.push(MenuItem::check(l.name(), cur == Some(*l)));
                        }
                        items
                    }),
                    MenuItem::sep(),
                    MenuItem::action("Zoom In", "Ctrl++"),
                    MenuItem::action("Zoom Out", "Ctrl+-"),
                    MenuItem::action("Reset Zoom", "Ctrl+0"),
                    MenuItem::action("Increase Sidebar Font", "Ctrl+Alt++"),
                    MenuItem::action("Decrease Sidebar Font", "Ctrl+Alt+-"),
                    MenuItem::action("Reset Sidebar Font", "Ctrl+Alt+0"),
                ],
            },
            MenuDef {
                label: "Tabs",
                items: vec![
                    MenuItem::action("Next Tab", "Ctrl+Tab"),
                    MenuItem::action("Previous Tab", "Ctrl+Shift+Tab"),
                    MenuItem::action_enabled("Move to Other View", "", multi_pane),
                    MenuItem::action_enabled("Mirror to Other View", "", multi_pane),
                ],
            },
            MenuDef {
                label: "Encoding",
                items: {
                    let cur = self.active_doc().map(|d| d.encoding).unwrap_or_default();
                    [
                        waypad_core::Encoding::Utf8,
                        waypad_core::Encoding::Utf16Le,
                        waypad_core::Encoding::Utf16Be,
                        waypad_core::Encoding::Latin1,
                    ]
                    .into_iter()
                    .map(|e| MenuItem::radio(e.label(), cur == e))
                    .collect()
                },
            },
            MenuDef {
                label: "Help",
                items: vec![MenuItem::action("About Waypad", "")],
            },
        ]
    }
}

fn restore_tab(
    docs: &mut DocumentStore,
    store: &Store,
    ts: &TabSession,
    shared_docs: &mut HashMap<String, DocId>,
) -> Tab {
    let id = if ts.id.is_empty() {
        fresh_id()
    } else {
        ts.id.clone()
    };
    // Second view of a mirrored document: take another reference on
    // the already-restored document (its caret/selection are the
    // shared ones) with this tab's own scroll and backup name.
    if let Some(&existing) = shared_docs.get(&id) {
        if docs.acquire(existing) == Some(existing) {
            return Tab {
                transient: false,
                placeholder: false,
                backup_rev: docs.get(existing).map(|d| d.revision).unwrap_or(0),
                backup: ts.backup.clone(),
                lex: crate::syntax::LexCache::new(),
                wrap: crate::editor::WrapCache::new(),
                lang: crate::syntax::Lang::from_key(&ts.language),
                width: crate::editor::WidthCache::new(),
                large: false,
                last_backup: None,
                preview: None,
                line_h: 0.0,
                view_h: 0.0,
                bookmarks: Default::default(),
                doc_id: existing,
                scroll: ts.scroll,
                scroll_x: ts.scroll_x,
            };
        }
    }
    let path = ts
        .path
        .as_ref()
        .filter(|p| !p.is_empty())
        .map(PathBuf::from);
    let mut doc = None;
    let mut backup_applied = false;
    if let Some(b) = &ts.backup {
        if let Ok(bytes) = store.read_backup_bytes(b) {
            if bytes.starts_with(waypad_core::piece_table::JOURNAL_MAGIC) {
                // Mapped-document journal: replay the edits over
                // the file as it is on disk now (length +
                // fingerprint checked; a changed file falls back
                // to opening the disk copy below).
                if let Some(p) = &path {
                    if let Ok(mut d) = Document::open_mapped(id.clone(), p) {
                        if d.apply_journal(&bytes) {
                            d.dirty = true;
                            doc = Some(d);
                            backup_applied = true;
                        }
                    }
                }
            } else if let Ok(text) = String::from_utf8(bytes) {
                let mut d = Document::from_text(id.clone(), &text, path.clone());
                d.dirty = true;
                doc = Some(d);
                backup_applied = true;
            }
        }
        if !backup_applied {
            // An unusable backup must not stay referenced by the
            // session: `sync_tab_backups` would skip rewriting it.
            let _ = store.remove_backup(b);
        }
    }
    let mut doc = doc.unwrap_or_else(|| match &path {
        Some(p) if p.exists() => {
            // Huge files restore through the mapped path instead of
            // loading into RAM, and a bounded-preview tab stays
            // bounded; a full read is never a fallback.
            let huge = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) > HUGE_FILE_BYTES;
            let opened = if ts.readonly {
                Document::open_preview(id.clone(), p, PREVIEW_BYTES)
            } else if huge {
                Document::open_mapped(id.clone(), p)
                    .or_else(|_| Document::open_preview(id.clone(), p, PREVIEW_BYTES))
            } else {
                Document::open(id.clone(), p)
            };
            opened.unwrap_or_else(|_| {
                let mut d = Document::from_text(id.clone(), "", path.clone());
                d.untitled_title = ts.title.clone();
                d
            })
        }
        _ if path.is_some() => {
            // The file is gone: keep the tab as an *untitled, dirty*
            // buffer named after it. Keeping the path with an empty
            // clean buffer would make Ctrl+S silently recreate an
            // empty file.
            let mut d = Document::from_text(id.clone(), "", None);
            d.dirty = true;
            d.untitled_title = ts.title.clone();
            d
        }
        _ => {
            let mut d = Document::from_text(id.clone(), "", path.clone());
            d.untitled_title = ts.title.clone();
            d
        }
    });
    if ts.dirty && !doc.dirty {
        // The session says this tab had unsaved changes, but no backup
        // could be applied (missing, unreadable, or a journal taken
        // against different bytes). Keep it marked modified: silently
        // presenting the disk copy as clean is how work disappears.
        doc.dirty = true;
    }
    let keep_backup = backup_applied && doc.dirty;
    doc.line_ending = parse_le(&ts.line_ending);
    doc.encoding = waypad_core::Encoding::from_key(&ts.encoding);
    doc.bom = ts.bom;
    // Sticky: a tab opened as a bounded preview must never become
    // editable just because the session did not record it.
    doc.readonly = ts.readonly || doc.readonly;
    doc.untitled_title = ts.title.clone();
    doc.caret = doc.buffer.clamp(Pos::new(ts.caret.0, ts.caret.1));
    doc.anchor = ts.anchor.map(|(l, c)| doc.buffer.clamp(Pos::new(l, c)));
    let backup_rev = if keep_backup { doc.revision } else { 0 };
    let doc_id = docs.add(doc);
    shared_docs.insert(id, doc_id);
    Tab {
        transient: false,
        placeholder: false,
        backup_rev,
        backup: if keep_backup { ts.backup.clone() } else { None },
        lex: crate::syntax::LexCache::new(),
        wrap: crate::editor::WrapCache::new(),
        lang: crate::syntax::Lang::from_key(&ts.language),
        width: crate::editor::WidthCache::new(),
        large: false,
        last_backup: None,
        preview: None,
        line_h: 0.0,
        view_h: 0.0,
        bookmarks: Default::default(),
        doc_id,
        scroll: ts.scroll,
        scroll_x: ts.scroll_x,
    }
}

// ---------------------------------------------------------------- find

/// Recompute the active tab's find hits when anything relevant changed.
impl App {
    fn refresh_find_matches(&mut self) {
        let Some(tab) = self
            .panes
            .get(self.active_pane)
            .and_then(|p| p.tabs.get(p.active))
        else {
            self.find_matches.clear();
            self.find_cache_key = None;
            return;
        };
        if !self.find.open || self.find.query.is_empty() || tab.large {
            self.find_matches.clear();
            self.find_cache_key = None;
            return;
        }
        let key = (
            tab.doc(&self.docs).id.clone(),
            tab.doc(&self.docs).revision,
            self.find.query.clone(),
            self.find.match_case,
            self.find.whole_word,
        );
        if self.find_cache_key.as_ref() != Some(&key) {
            self.find_matches = waypad_core::search::collect(
                tab.doc(&self.docs),
                &self.find.query,
                self.find.match_case,
                self.find.whole_word,
                2000,
            );
            self.find_cache_key = Some(key);
        }
    }
}

/// Does `text` equal `query` (under the case option)?
fn text_matches(text: &str, query: &str, match_case: bool) -> bool {
    if match_case {
        text == query
    } else {
        text.to_lowercase() == query.to_lowercase()
    }
}

/// Replace every occurrence in one document; returns the count.
fn replace_all_in_doc(
    doc: &mut Document,
    query: &str,
    replacement: &str,
    case: bool,
    whole: bool,
) -> usize {
    let mut count = 0usize;
    let mut from = Pos::new(0, 0);
    while let Some((lo, hi)) = waypad_core::search::find(doc, query, case, whole, from, false) {
        if lo < from {
            break;
        }
        doc.replace_range(lo, hi, replacement);
        from = doc.caret;
        count += 1;
        if count > 100_000 {
            break;
        }
    }
    count
}

// ---------------------------------------------------------------- layout

fn layout_walk(
    node: &LayoutNode,
    rect: Rect,
    rects: &mut [Rect],
    splitters: &mut Vec<SplitterHit>,
    path: &mut Vec<usize>,
) {
    match node {
        LayoutNode::Leaf { pane } => {
            if *pane < rects.len() {
                rects[*pane] = rect;
            }
        }
        LayoutNode::Split {
            dir,
            ratio,
            first,
            second,
        } => match dir {
            SplitDir::Row => {
                let usable = (rect.w - SPLIT_GAP).max(0.0);
                let aw = usable * ratio;
                path.push(0);
                layout_walk(
                    first,
                    Rect::new(rect.x, rect.y, aw, rect.h),
                    rects,
                    splitters,
                    path,
                );
                path.pop();
                splitters.push(SplitterHit {
                    path: path.clone(),
                    rect: Rect::new(rect.x + aw, rect.y, SPLIT_GAP, rect.h),
                    area: rect,
                    dir: SplitDir::Row,
                });
                path.push(1);
                layout_walk(
                    second,
                    Rect::new(rect.x + aw + SPLIT_GAP, rect.y, usable - aw, rect.h),
                    rects,
                    splitters,
                    path,
                );
                path.pop();
            }
            SplitDir::Column => {
                let usable = (rect.h - SPLIT_GAP).max(0.0);
                let ah = usable * ratio;
                path.push(0);
                layout_walk(
                    first,
                    Rect::new(rect.x, rect.y, rect.w, ah),
                    rects,
                    splitters,
                    path,
                );
                path.pop();
                splitters.push(SplitterHit {
                    path: path.clone(),
                    rect: Rect::new(rect.x, rect.y + ah, rect.w, SPLIT_GAP),
                    area: rect,
                    dir: SplitDir::Column,
                });
                path.push(1);
                layout_walk(
                    second,
                    Rect::new(rect.x, rect.y + ah + SPLIT_GAP, rect.w, usable - ah),
                    rects,
                    splitters,
                    path,
                );
                path.pop();
            }
        },
    }
}

// ---------------------------------------------------------------- pane drawing

/// Backup cadence: small buffers are rewritten as soon as they
/// change; large ones at most every [`LARGE_BACKUP_INTERVAL`] so
/// typing in a 100 MB buffer does not rewrite it 4x per second.
pub const LARGE_BACKUP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Write backups for dirty tabs (throttled for the autosave tick,
/// unthrottled on exit), drop backups of clean tabs and collect the
/// live backup names. Takes the fields explicitly: the accessors
/// cannot be used where the document and the store are both needed.
/// Backup files referenced by extra-window slot files. Backup names
/// are derived from the buffer id, so a dirty tab's backup is
/// referenced even before its slot's next save lands.
fn slot_referenced_backups(store: &Store) -> HashSet<String> {
    let mut keep = HashSet::new();
    for state in store.load_window_states() {
        for pane in &state.panes {
            for tab in &pane.tabs {
                if let Some(b) = &tab.backup {
                    keep.insert(b.clone());
                }
                if tab.dirty {
                    keep.insert(Store::backup_name(&tab.id));
                }
            }
        }
    }
    keep
}

/// Any slot window (other than the primary's own "main" registration)
/// with a still-running process?
fn any_slot_alive(store: &Store) -> bool {
    store
        .window_pids()
        .iter()
        .any(|(id, pid)| id != "main" && Store::process_alive(*pid))
}

/// Brief wait (≤2 s) for sibling window processes to finish their
/// own save-and-exit after an Exit-all broadcast.
fn wait_for_sibling_pids(store: &Store) {
    for _ in 0..200 {
        if !any_slot_alive(store) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn sync_tab_backups(
    panes: &mut [Pane],
    docs: &DocumentStore,
    store: &Store,
    throttle: bool,
    keep: &mut HashSet<String>,
) {
    for pane in panes.iter_mut() {
        for tab in pane.tabs.iter_mut() {
            if tab.doc(&docs).dirty {
                let since = tab.last_backup.map(|t| t.elapsed());
                let due = !throttle || backup_allowed(tab.large, since);
                if due && (tab.backup.is_none() || tab.backup_rev != tab.doc(&docs).revision) {
                    // Mapped (huge) documents back up as a journal -
                    // piece list + add buffer - instead of rewriting
                    // gigabytes of text on every autosave settle; a
                    // restart replays it over the file as-is on disk.
                    // Always journaled: a size cap here would leave the
                    // edits with no backup at all, because a full-text
                    // backup at that size is never taken either.
                    // Huge non-mapped documents still skip backups.
                    let mapped = tab.doc(&docs).mapped;
                    if mapped || tab.doc(&docs).buffer.byte_len() as u64 <= HUGE_FILE_BYTES {
                        if let Ok(name) = store.write_backup_with(&tab.doc(&docs).id, |f| {
                            if mapped {
                                tab.doc(&docs).write_journal_to(f)
                            } else {
                                tab.doc(&docs).write_text_to(f)
                            }
                        }) {
                            tab.backup = Some(name);
                            tab.backup_rev = tab.doc(&docs).revision;
                            tab.last_backup = Some(Instant::now());
                        }
                    }
                }
                if let Some(b) = &tab.backup {
                    keep.insert(b.clone());
                }
            } else if let Some(b) = tab.backup.take() {
                let _ = store.remove_backup(&b);
            }
        }
    }
}

fn backup_allowed(large: bool, since_last: Option<std::time::Duration>) -> bool {
    match since_last {
        None => true,
        Some(d) => !large || d >= LARGE_BACKUP_INTERVAL,
    }
}

/// Next pane in layout order, wrapping around.
fn next_pane(leaves: &[usize], current: usize, forward: bool) -> usize {
    if leaves.is_empty() {
        return current;
    }
    if leaves.len() == 1 {
        return leaves[0];
    }
    let idx = leaves.iter().position(|p| *p == current).unwrap_or(0);
    let n = leaves.len();
    leaves[if forward {
        (idx + 1) % n
    } else {
        (idx + n - 1) % n
    }]
}

/// Next (or previous) bookmarked line from `line`, wrapping around.
fn next_bookmark(
    set: &std::collections::BTreeSet<usize>,
    line: usize,
    forward: bool,
) -> Option<usize> {
    if set.is_empty() {
        return None;
    }
    if forward {
        set.range(line + 1..)
            .next()
            .copied()
            .or_else(|| set.iter().next().copied())
    } else {
        set.range(..line)
            .next_back()
            .copied()
            .or_else(|| set.iter().next_back().copied())
    }
}

/// Index a tab would be dropped on for pointer x, given the left
/// edges and widths of the tabs (`None` if the slices differ).
fn tab_index_at(lefts: &[f64], widths: &[f64], x: f64) -> usize {
    if widths.is_empty() || lefts.len() != widths.len() {
        return 0;
    }
    for (i, (l, w)) in lefts.iter().zip(widths).enumerate() {
        if x < l + w / 2.0 {
            return i;
        }
    }
    widths.len() - 1
}

/// Document ids with more than one *live* tab view (mirrors). Closed
/// tab history still holds DocId references for reopen, so
/// `DocumentStore::is_shared` is not enough here.
fn live_shared_docs(panes: &[Pane]) -> HashSet<DocId> {
    let mut counts: HashMap<DocId, usize> = HashMap::new();
    for t in panes.iter().flat_map(|p| p.tabs.iter()) {
        *counts.entry(t.doc_id).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(id, _)| id)
        .collect()
}

fn tab_title(tab: &Tab, docs: &DocumentStore, shared: &HashSet<DocId>) -> String {
    // Mirrored tabs (a second view of a shared document) carry the
    // same marker the old read-only mirror strip showed.
    if shared.contains(&tab.doc_id) {
        format!("⇄ {}", tab.doc(docs).title())
    } else {
        tab.doc(docs).title()
    }
}

fn tab_width(ui: &Ui, tab: &Tab, docs: &DocumentStore, shared: &HashSet<DocId>) -> f64 {
    (ui.measure(&tab_title(tab, docs, shared), FontKind::Sans, 13.0) + 54.0).clamp(90.0, 220.0)
}

#[allow(clippy::too_many_arguments)]
fn draw_pane(
    ui: &mut Ui,
    pane: &mut Pane,
    pane_idx: usize,
    style: &EditorStyle,
    find_matches: &[(Pos, Pos)],
    fcx: &mut FrameCtx,
    docs: &mut DocumentStore,
    lsp: &crate::lsp_client::LspHub,
    shared: &HashSet<DocId>,
) {
    let strip = pane.strip_rect;
    let editor_rect = pane.editor_rect;
    // ---- tab strip ----
    ui.fill(strip, ui.st.palette.window);
    let mut active_range: Option<(f64, f64)> = None;
    // Empty untitled placeholder tabs are not shown: like Sublime,
    // an empty buffer has no tab until it has content.
    let visible: Vec<usize> = (0..pane.tabs.len())
        .filter(|&i| {
            let t = &pane.tabs[i];
            let d = t.doc(docs);
            !t.placeholder || t.transient || d.path.is_some() || d.dirty || !d.buffer.is_empty()
        })
        .collect();
    let widths: Vec<f64> = visible
        .iter()
        .map(|&i| tab_width(ui, &pane.tabs[i], docs, shared))
        .collect();
    let avail = (strip.w - 32.0).max(10.0);
    let total: f64 = widths.iter().map(|w| w + 2.0).sum::<f64>();
    if let Some(pos) = visible.iter().position(|&i| i == pane.active) {
        if total > avail {
            let active_start: f64 = widths[..pos].iter().map(|w| w + 2.0).sum();
            let active_end = active_start + widths[pos];
            if active_end - pane.tab_scroll > avail {
                pane.tab_scroll = active_end - avail;
            }
            if active_start < pane.tab_scroll {
                pane.tab_scroll = active_start;
            }
        }
    }
    if total <= avail {
        pane.tab_scroll = 0.0;
    }
    let mut x = strip.x + 2.0 - pane.tab_scroll;
    let mut tab_lefts: Vec<f64> = Vec::with_capacity(pane.tabs.len());
    for (vi, &i) in visible.iter().enumerate() {
        tab_lefts.push(x);
        let tw = widths[vi];
        let tr = Rect::new(x, strip.y + 3.0, tw, strip.h - 3.0);
        if tr.right() > strip.x + 1.0 && tr.x < strip.right() - 30.0 {
            let is_active_tab = i == pane.active;
            let hovered = ui.hovered(tr);
            if hovered {
                let label = pane.tabs[i]
                    .doc(docs)
                    .path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| tab_title(&pane.tabs[i], docs, shared));
                *fcx.hint = Some((label, tr));
            }
            let bg = if is_active_tab {
                ui.st.palette.surface
            } else if hovered {
                ui.st.palette.button_hover
            } else {
                ui.st.palette.window
            };
            ui.fill_rrect(tr, 4.0, bg);
            if is_active_tab {
                ui.fill(Rect::new(tr.x, tr.y, tr.w, 2.0), ui.st.palette.accent);
                active_range = Some((tr.x, tr.right()));
            }
            let dirty = pane.tabs[i].doc(&docs).dirty;
            let mut tx = tr.x + 8.0;
            if dirty {
                ui.fill(
                    Rect::new(tx, tr.y + tr.h / 2.0 - 3.0, 6.0, 6.0),
                    ui.st.palette.accent,
                );
                tx += 10.0;
            }
            let title = tab_title(&pane.tabs[i], docs, shared);
            // Preview tabs are italic, like Sublime.
            let kind = if pane.tabs[i].transient {
                FontKind::SansItalic
            } else {
                FontKind::Sans
            };
            let shown = elide(ui, &title, kind, 13.0, (tr.right() - 24.0 - tx).max(10.0));
            ui.text(
                tx,
                ui.line_top(tr, 13.0),
                &shown,
                kind,
                13.0,
                if is_active_tab {
                    ui.st.palette.text
                } else {
                    ui.st.palette.text_dim
                },
            );
            let cr = Rect::new(tr.right() - 21.0, tr.y + (tr.h - 18.0) / 2.0, 18.0, 18.0);
            if ui.button(&format!("tc-{pane_idx}-{i}"), cr, "×", true) {
                fcx.actions.push(Action::CloseTabAt(pane_idx, i));
            }
            if ui.pressed(&format!("tab-{pane_idx}-{i}"), tr) {
                // Double-click promotes a preview tab to a permanent
                // one (Sublime does the same in the tab strip).
                if fcx.press_double {
                    pane.tabs[i].transient = false;
                }
                fcx.actions.push(Action::ActivateTab(pane_idx, i));
                *fcx.tab_drag = Some((pane_idx, i, ui.st.press.map(|p| p.0).unwrap_or(tr.x)));
            }
            if let Some((mx, my)) = ui.st.middle_press {
                if tr.contains(mx, my) && !fcx.modal {
                    fcx.actions.push(Action::CloseTabAt(pane_idx, i));
                }
            }
            if let Some((mx, my)) = ui.st.right_press {
                if tr.contains(mx, my) && !fcx.modal {
                    let has_path = pane.tabs[i].doc(&docs).path.is_some();
                    *fcx.ctx_menu = Some(CtxMenu {
                        x: mx,
                        y: my,
                        items: vec![
                            CtxItem::act("Close", Action::CloseTabAt(pane_idx, i), true),
                            CtxItem::act("Close Others", Action::CloseOthers(pane_idx, i), true),
                            CtxItem::act("Close All", Action::CloseAllTabs, true),
                            CtxItem::Sep,
                            CtxItem::act(
                                "Move to Other View",
                                Action::MoveTabFrom(pane_idx, i),
                                fcx.multi_pane,
                            ),
                            CtxItem::act(
                                "Mirror to Other View",
                                Action::MirrorTabAt(pane_idx, i),
                                fcx.multi_pane,
                            ),
                            CtxItem::act("Copy Path", Action::CopyPath(pane_idx, i), has_path),
                        ],
                    });
                }
            }
        }
        x += tw + 2.0;
    }
    // The strip's bottom rule is one continuous line under the tabs,
    // broken only where the active tab merges with the editor below.
    // Drawing it after the tabs keeps it from showing as short dashes
    // in the gaps between them.
    let (al, ar) = active_range.unwrap_or((strip.x, strip.x));
    if al > strip.x {
        ui.hline(
            strip.x,
            al.min(strip.right()),
            strip.bottom() - 0.5,
            ui.st.palette.border,
        );
    }
    if ar < strip.right() {
        ui.hline(
            ar.max(strip.x),
            strip.right(),
            strip.bottom() - 0.5,
            ui.st.palette.border,
        );
    }
    // Dragging a tab past its neighbours reorders it live.
    if fcx.left_down {
        if let Some((dp, dt, sx)) = *fcx.tab_drag {
            if dp == pane_idx && tab_lefts.len() == pane.tabs.len() {
                let (px, _) = ui.st.pointer;
                if (px - sx).abs() > 8.0 {
                    let target = tab_index_at(&tab_lefts, &widths, px);
                    if target != dt {
                        fcx.actions.push(Action::ReorderTab(pane_idx, dt, target));
                    }
                }
            }
        }
    }
    // Double-click on empty strip space opens a new tab.
    if let Some((px, py)) = ui.st.press {
        if strip.contains(px, py) && !ui.st.press_claimed && fcx.press_double {
            ui.st.press_claimed = true;
            fcx.actions.push(Action::NewTabIn(pane_idx));
        }
    }

    // ---- editor ----
    if pane.tabs.is_empty() {
        ui.fill(editor_rect, ui.st.palette.field_bg);
        return;
    }
    let active_tab = pane.active.min(pane.tabs.len() - 1);
    let is_focused_pane = pane_idx == fcx.active_pane;
    for i in 0..pane.tabs.len() {
        let tab = &mut pane.tabs[i];
        let is_current = i == active_tab;
        if !is_current {
            continue;
        }
        if let Some(lines) = tab.preview.as_ref().map(|p| p.line_count()) {
            // Mapped large file: render and scroll the virtual view.
            let m = editor::metrics_for(ui, lines, editor_rect, style);
            tab.line_h = m.line_h;
            tab.view_h = editor_rect.h;
            let max = (lines as f64 * m.line_h - editor_rect.h).max(0.0);
            if editor_rect.contains(ui.st.pointer.0, ui.st.pointer.1) && ui.st.wheel != 0 {
                // Wayland: positive = scroll down = later lines, so the
                // offset grows (this was inverted before).
                tab.scroll += ui.st.wheel as f64 * m.line_h * 3.0;
                tab.scroll = tab.scroll.clamp(0.0, max);
                ui.st.wheel = 0;
            }
            tab.scroll = tab.scroll.clamp(0.0, max);
            let pv = tab.preview.as_ref().unwrap();
            editor::draw_mapped(ui, pv, editor_rect, tab.scroll, style);
            continue;
        }
        // Large files run without wrap (the row map is O(file) per edit).
        let large = tab.large;
        let own_style;
        let style: &EditorStyle = if large && style.word_wrap {
            own_style = EditorStyle {
                word_wrap: false,
                ..style.clone()
            };
            &own_style
        } else {
            style
        };
        editor::clamp_scroll(
            ui,
            tab.doc(&docs),
            editor_rect,
            &mut tab.scroll,
            style,
            &mut tab.wrap,
        );
        // Wheel scroll.
        if editor_rect.contains(ui.st.pointer.0, ui.st.pointer.1) {
            if ui.st.wheel != 0 {
                let m = editor::metrics(ui, tab.doc(&docs), editor_rect, style);
                // Wayland: positive = scroll down = later lines, so the
                // offset grows (this was inverted before).
                tab.scroll += ui.st.wheel as f64 * m.line_h * 3.0;
                ui.st.wheel = 0;
                editor::clamp_scroll(
                    ui,
                    tab.doc(&docs),
                    editor_rect,
                    &mut tab.scroll,
                    style,
                    &mut tab.wrap,
                );
            }
            if ui.st.wheel_x != 0 {
                let m = editor::metrics(ui, tab.doc(&docs), editor_rect, style);
                tab.scroll_x += ui.st.wheel_x as f64 * m.char_w * 4.0;
                // Never scroll past the widest visible line.
                let max =
                    editor::max_scroll_x(ui, tab.doc(&docs), editor_rect, style, &mut tab.width);
                tab.scroll_x = tab.scroll_x.clamp(0.0, max);
                ui.st.wheel_x = 0;
            }
        }
        // Caret reveal requested by a key/menu/tab switch.
        if is_focused_pane && *fcx.pending_ensure {
            editor::ensure_visible(
                ui,
                tab.doc(&docs),
                editor_rect,
                &mut tab.scroll,
                &mut tab.scroll_x,
                style,
                &mut tab.wrap,
            );
            *fcx.pending_ensure = false;
        }
        // Scrollbar: claims the press before the text underneath.
        if !fcx.modal {
            if let Some(g) = editor::vscrollbar(
                ui,
                tab.doc(&docs),
                editor_rect,
                tab.scroll,
                style,
                &mut tab.wrap,
            ) {
                if let Some((px, py)) = ui.st.press {
                    if g.track.contains(px, py) && !ui.st.press_claimed && !ui.st.blocked(px, py) {
                        ui.st.press_claimed = true;
                        if g.thumb.contains(px, py) {
                            *fcx.sb_drag = Some((pane_idx, i, false, py - g.thumb.y));
                        } else if py < g.thumb.y {
                            tab.scroll -= editor_rect.h;
                        } else {
                            tab.scroll += editor_rect.h;
                        }
                        editor::clamp_scroll(
                            ui,
                            tab.doc(&docs),
                            editor_rect,
                            &mut tab.scroll,
                            style,
                            &mut tab.wrap,
                        );
                    }
                }
                if fcx.left_down {
                    if let Some((sp, st, horiz, grab)) = *fcx.sb_drag {
                        if sp == pane_idx && st == i && !horiz {
                            let (_, py) = ui.st.pointer;
                            let span = (g.track.h - g.thumb.h).max(1.0);
                            let t = ((py - g.track.y - grab) / span).clamp(0.0, 1.0);
                            let max = editor::max_scroll(
                                ui,
                                tab.doc(&docs),
                                editor_rect,
                                style,
                                &mut tab.wrap,
                            );
                            tab.scroll = t * max;
                        }
                    }
                }
            }
        }
        // Horizontal scrollbar (long lines).
        if !fcx.modal {
            if let Some((track, thumb)) = editor::hscrollbar(
                ui,
                tab.doc(&docs),
                editor_rect,
                tab.scroll_x,
                style,
                &mut tab.width,
            ) {
                if let Some((px, py)) = ui.st.press {
                    if track.contains(px, py) && !ui.st.press_claimed && !ui.st.blocked(px, py) {
                        ui.st.press_claimed = true;
                        if thumb.contains(px, py) {
                            *fcx.sb_drag = Some((pane_idx, i, true, px - thumb.x));
                        } else {
                            let max = editor::max_scroll_x(
                                ui,
                                tab.doc(&docs),
                                editor_rect,
                                style,
                                &mut tab.width,
                            );
                            if px < thumb.x {
                                tab.scroll_x = (tab.scroll_x - editor_rect.w).max(0.0);
                            } else {
                                tab.scroll_x = (tab.scroll_x + editor_rect.w).min(max);
                            }
                        }
                    }
                }
                if fcx.left_down {
                    if let Some((sp, st, horiz, grab)) = *fcx.sb_drag {
                        if sp == pane_idx && st == i && horiz {
                            let (px, _) = ui.st.pointer;
                            let span = (track.w - thumb.w).max(1.0);
                            let t = ((px - track.x - grab) / span).clamp(0.0, 1.0);
                            let max = editor::max_scroll_x(
                                ui,
                                tab.doc(&docs),
                                editor_rect,
                                style,
                                &mut tab.width,
                            );
                            tab.scroll_x = t * max;
                        }
                    }
                }
            }
        }
        // Right-click opens the editor context menu and targets the
        // pane/tab that was clicked, not whichever pane had focus.
        if let Some((px, py)) = ui.st.right_press {
            if editor_rect.contains(px, py) && !fcx.modal {
                fcx.actions.push(Action::ActivateTab(pane_idx, i));
                *fcx.ctx_menu = Some(CtxMenu {
                    x: px,
                    y: py,
                    items: ctx_items(tab, docs),
                });
            }
        }
        // Click / drag selection.
        if !fcx.modal {
            if let Some((mx, my)) = ui.st.middle_press {
                if editor_rect.contains(mx, my) {
                    let pos = editor::pos_at_point(
                        ui,
                        tab.doc(&docs),
                        editor_rect,
                        tab.scroll,
                        tab.scroll_x,
                        style,
                        &mut tab.wrap,
                        mx,
                        my,
                    );
                    *fcx.column = Some((pos, pos));
                    tab.doc_mut(docs).set_column_selection(pos, pos);
                    *fcx.selecting = Some((pane_idx, i));
                }
            }
            let mut press: Option<(f64, f64)> = None;
            if let Some((px, py)) = ui.st.press {
                if editor_rect.contains(px, py) && !ui.st.press_claimed && !ui.st.blocked(px, py) {
                    ui.st.press_claimed = true;
                    press = Some((px, py));
                }
            }
            if let Some((px, py)) = press {
                ui.st.focus = None;
                let pos = editor::pos_at_point(
                    ui,
                    tab.doc(&docs),
                    editor_rect,
                    tab.scroll,
                    tab.scroll_x,
                    style,
                    &mut tab.wrap,
                    px,
                    py,
                );
                // The margin left of the line numbers toggles bookmarks.
                if px < editor_rect.x + 16.0 && style.show_line_numbers {
                    if !tab.bookmarks.remove(&pos.line) {
                        tab.bookmarks.insert(pos.line);
                    }
                } else if fcx.alt {
                    *fcx.column = Some((pos, pos));
                    tab.doc_mut(docs).set_column_selection(pos, pos);
                } else if fcx.ctrl {
                    tab.doc_mut(docs).add_cursor(pos, None);
                } else if fcx.press_double {
                    tab.doc_mut(docs).select_word_at(pos);
                } else {
                    tab.doc_mut(docs).click_caret(pos, fcx.shift);
                }
                *fcx.selecting = Some((pane_idx, i));
                editor::ensure_visible(
                    ui,
                    tab.doc(&docs),
                    editor_rect,
                    &mut tab.scroll,
                    &mut tab.scroll_x,
                    style,
                    &mut tab.wrap,
                );
                ui.st.focus = None;
            }
            // Drag: column selection first, then normal selection.
            // Skipped on the press frame itself: the press already set
            // the selection (a double-click selects a word), and
            // extending to the unchanged pointer position would shrink
            // it again.
            if press.is_none()
                && (fcx.left_down || fcx.middle_down)
                && *fcx.selecting == Some((pane_idx, i))
            {
                if let Some((anchor, _)) = *fcx.column {
                    let (px, py) = ui.st.pointer;
                    let pos = editor::pos_at_point(
                        ui,
                        tab.doc(&docs),
                        editor_rect,
                        tab.scroll,
                        tab.scroll_x,
                        style,
                        &mut tab.wrap,
                        px,
                        py,
                    );
                    *fcx.column = Some((anchor, pos));
                    tab.doc_mut(docs).set_column_selection(anchor, pos);
                    editor::ensure_visible(
                        ui,
                        tab.doc(&docs),
                        editor_rect,
                        &mut tab.scroll,
                        &mut tab.scroll_x,
                        style,
                        &mut tab.wrap,
                    );
                    ui.st.focus = None;
                } else if fcx.left_down {
                    let (px, py) = ui.st.pointer;
                    let m = editor::metrics(ui, tab.doc(&docs), editor_rect, style);
                    if py < editor_rect.y {
                        tab.scroll = (tab.scroll - m.line_h).max(0.0);
                    } else if py > editor_rect.bottom() {
                        tab.scroll += m.line_h;
                        editor::clamp_scroll(
                            ui,
                            tab.doc(&docs),
                            editor_rect,
                            &mut tab.scroll,
                            style,
                            &mut tab.wrap,
                        );
                    }
                    let pos = editor::pos_at_point(
                        ui,
                        tab.doc(&docs),
                        editor_rect,
                        tab.scroll,
                        tab.scroll_x,
                        style,
                        &mut tab.wrap,
                        px,
                        py,
                    );
                    tab.doc_mut(docs).click_caret(pos, true);
                    editor::ensure_visible(
                        ui,
                        tab.doc(&docs),
                        editor_rect,
                        &mut tab.scroll,
                        &mut tab.scroll_x,
                        style,
                        &mut tab.wrap,
                    );
                }
            }
        }
        let active = is_focused_pane && is_current && !fcx.modal;
        let lang = if large {
            crate::syntax::Lang::Plain
        } else {
            tab.lang
                .unwrap_or_else(|| crate::syntax::detect(tab.doc(&docs).path.as_deref()))
        };
        let syn = if lang == crate::syntax::Lang::Plain {
            None
        } else {
            Some((lang, &mut tab.lex))
        };
        let diags: &[waypad_core::lsp::Diagnostic] = if large {
            &[]
        } else {
            doc_uri(docs.get(tab.doc_id).expect("tab document alive"))
                .map(|u| lsp.diagnostics_for(&u))
                .unwrap_or(&[])
        };
        editor::draw(
            ui,
            docs.get(tab.doc_id).expect("tab document alive"),
            if is_focused_pane && !large {
                find_matches
            } else {
                &[]
            },
            editor_rect,
            tab.scroll,
            tab.scroll_x,
            style,
            active,
            fcx.blink,
            syn,
            &mut tab.wrap,
            &mut tab.width,
            large,
            &tab.bookmarks,
            diags,
        );
    }
}

// ---------------------------------------------------------------- toolbar

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolIcon {
    New,
    Open,
    Save,
    SaveAs,
    Close,
    Cut,
    Copy,
    Paste,
    Undo,
    Redo,
    Find,
    Replace,
    ZoomIn,
    ZoomOut,
    Wrap,
    SplitH,
    SplitV,
}

impl App {
    /// Icon toolbar under the menu bar. Returns the
    /// hovered button (label, rect) for a tooltip drawn later.
    fn draw_toolbar(
        &self,
        ui: &mut Ui,
        w: f64,
        top: f64,
        actions: &mut Vec<Action>,
    ) -> Option<(String, Rect)> {
        let bar = Rect::new(0.0, top + MENU_H, w, TOOLBAR_H);
        ui.fill(bar, ui.st.palette.window);
        ui.hline(bar.x, bar.right(), bar.bottom() - 0.5, ui.st.palette.border);
        let can_undo = self.active_doc().map(|d| d.can_undo()).unwrap_or(false);
        let can_redo = self.active_doc().map(|d| d.can_redo()).unwrap_or(false);
        let has_sel = self
            .active_doc()
            .map(|d| d.selection_range().is_some())
            .unwrap_or(false);
        let multi = self.panes.len() > 1;
        let items: [(ToolIcon, &str, Action, bool); 18] = [
            (ToolIcon::New, "New", Action::NewTabIn(usize::MAX), true),
            (ToolIcon::Open, "Open", Action::Open, true),
            (ToolIcon::Save, "Save", Action::Save, true),
            (ToolIcon::SaveAs, "Save As", Action::SaveAs, true),
            (ToolIcon::Close, "Close Tab", Action::CloseActiveTab, true),
            (ToolIcon::Cut, "Cut", Action::Cut, has_sel),
            (ToolIcon::Copy, "Copy", Action::Copy, has_sel),
            (ToolIcon::Paste, "Paste", Action::Paste, true),
            (ToolIcon::Undo, "Undo", Action::Undo, can_undo),
            (ToolIcon::Redo, "Redo", Action::Redo, can_redo),
            (ToolIcon::Find, "Find", Action::Find, true),
            (ToolIcon::Replace, "Replace", Action::Replace, true),
            (ToolIcon::ZoomOut, "Zoom Out", Action::ZoomOut, true),
            (ToolIcon::ZoomIn, "Zoom In", Action::ZoomIn, true),
            (ToolIcon::Wrap, "Word Wrap", Action::ToggleWordWrap, true),
            (ToolIcon::SplitH, "Split Right", Action::SplitRow, true),
            (ToolIcon::SplitV, "Split Down", Action::SplitColumn, true),
            (
                ToolIcon::SplitH,
                "Move to Other View",
                Action::MoveTabOther,
                multi,
            ),
        ];
        let groups = [5usize, 8, 10, 12, 15, 17];
        let mut x = 6.0;
        let y = top + MENU_H + 3.0;
        let mut hint = None;
        for (i, (icon, label, action, enabled)) in items.iter().enumerate() {
            if groups.contains(&i) {
                ui.fill(Rect::new(x + 3.0, y + 4.0, 1.0, 16.0), ui.st.palette.border);
                x += 9.0;
            }
            let r = Rect::new(x, y, 24.0, 24.0);
            let hovered = ui.hovered(r);
            if ui.tool_button(&format!("tb-{i}"), r, "", *enabled) {
                actions.push(action.clone());
            }
            let color = if !*enabled {
                ui.st.palette.border
            } else if hovered {
                ui.st.palette.text
            } else {
                ui.st.palette.text_dim
            };
            draw_tool_icon(ui, *icon, r, color);
            if hovered && *enabled {
                hint = Some((label.to_string(), r));
            }
            x += 26.0;
        }
        hint
    }
}

/// Width of the toplevel surface (toolbar spans it fully).
impl App {
    /// Custom titlebar for compositors without server-side
    /// decorations (GNOME/Mutter): title, window buttons, drag to
    /// move and edge resize via xdg_toplevel requests.
    fn draw_titlebar(&mut self, ui: &mut Ui, w: f64, h: f64) -> f64 {
        let r = Rect::new(0.0, 0.0, w, TITLE_H);
        ui.fill(r, ui.st.palette.window);
        ui.hline(0.0, w, r.bottom() - 0.5, ui.st.palette.border);
        let bw = 36.0;
        let buttons = [
            ("csd-min", Rect::new(w - 3.0 * bw, 0.0, bw, TITLE_H)),
            ("csd-max", Rect::new(w - 2.0 * bw, 0.0, bw, TITLE_H)),
            ("csd-close", Rect::new(w - bw, 0.0, bw, TITLE_H)),
        ];
        for (id, rect) in buttons {
            let hovered = ui.hovered(rect);
            if hovered {
                let col = if id == "csd-close" {
                    (0.85, 0.25, 0.25)
                } else {
                    ui.st.palette.button_hover
                };
                ui.fill(rect, col);
            }
            let c = if hovered && id == "csd-close" {
                (1.0, 1.0, 1.0)
            } else {
                ui.st.palette.text
            };
            ui.ctx.set_source_rgb(c.0, c.1, c.2);
            ui.ctx.set_line_width(1.3);
            let cx = rect.x + rect.w / 2.0;
            let cy = rect.y + rect.h / 2.0;
            match id {
                "csd-min" => {
                    ui.ctx.move_to(cx - 5.0, cy + 4.0);
                    ui.ctx.line_to(cx + 5.0, cy + 4.0);
                }
                "csd-max" => {
                    if self.toplevel_maximized {
                        ui.ctx.rectangle(cx - 4.5, cy - 4.5, 7.5, 7.5);
                        ui.ctx.rectangle(cx - 1.5, cy - 1.5, 7.5, 7.5);
                    } else {
                        ui.ctx.rectangle(cx - 5.0, cy - 4.5, 10.0, 9.0);
                    }
                }
                _ => {
                    ui.ctx.move_to(cx - 5.0, cy - 5.0);
                    ui.ctx.line_to(cx + 5.0, cy + 5.0);
                    ui.ctx.move_to(cx + 5.0, cy - 5.0);
                    ui.ctx.line_to(cx - 5.0, cy + 5.0);
                }
            }
            let _ = ui.ctx.stroke();
            if ui.clickable(id, rect) {
                match id {
                    "csd-min" => {
                        if let Some(tl) = self.toplevel.as_ref() {
                            tl.set_minimized();
                        }
                    }
                    "csd-max" => self.toggle_maximized(),
                    _ => self.request_close_window(),
                }
            }
        }
        let title = self.last_title.clone();
        let tw = ui.measure(&title, FontKind::Sans, 13.0);
        ui.text(
            ((w - tw) / 2.0).max(8.0),
            ui.line_top(r, 13.0),
            &title,
            FontKind::Sans,
            13.0,
            ui.st.palette.text,
        );
        if let Some((px, py)) = ui.st.press {
            if !ui.st.press_claimed {
                let edge = 8.0;
                let (left, right, top, bottom) =
                    (px < edge, px > w - edge, py < edge, py > h - edge);
                use wayland_protocols::xdg::shell::client::xdg_toplevel::ResizeEdge;
                let edges = match (left, right, top, bottom) {
                    (true, _, true, _) => Some(ResizeEdge::TopLeft),
                    (_, true, true, _) => Some(ResizeEdge::TopRight),
                    (true, _, _, true) => Some(ResizeEdge::BottomLeft),
                    (_, true, _, true) => Some(ResizeEdge::BottomRight),
                    (true, _, _, _) => Some(ResizeEdge::Left),
                    (_, true, _, _) => Some(ResizeEdge::Right),
                    (_, _, true, _) => Some(ResizeEdge::Top),
                    (_, _, _, true) => Some(ResizeEdge::Bottom),
                    _ => None,
                };
                if let Some(edges) = edges {
                    if !self.toplevel_maximized {
                        ui.st.press_claimed = true;
                        if let (Some(tl), Some(seat)) = (self.toplevel.as_ref(), self.seat.as_ref())
                        {
                            tl.resize(seat, self.serial, edges);
                        }
                    }
                } else if r.contains(px, py) {
                    ui.st.press_claimed = true;
                    if self.press_double {
                        self.press_double = false;
                        self.toggle_maximized();
                    } else if !self.toplevel_maximized {
                        if let (Some(tl), Some(seat)) = (self.toplevel.as_ref(), self.seat.as_ref())
                        {
                            tl._move(seat, self.serial);
                        }
                    }
                }
            }
        }
        TITLE_H
    }
}

/// LSP hover popup: plain text lines in a panel near the pointer,
/// clamped into the window (flipping above the anchor when needed).
fn draw_lsp_hover(ui: &mut Ui, text: &str, ax: f64, ay: f64, win_w: f64, win_h: f64) {
    let max_w = 480.0f64.min((win_w - 16.0).max(80.0));
    let font = 12.0;
    let line_h = 16.0;
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines().take(14) {
        let mut line = raw.to_string();
        while line.len() > 1 && ui.measure(&line, FontKind::Sans, font) > max_w - 16.0 {
            line.pop();
        }
        if line.len() < raw.len() {
            line.push('…');
        }
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    let width = lines
        .iter()
        .map(|l| ui.measure(l, FontKind::Sans, font))
        .fold(0.0f64, f64::max)
        + 16.0;
    let height = lines.len() as f64 * line_h + 12.0;
    let x = (ax + 10.0).min((win_w - width - 4.0).max(4.0)).max(4.0);
    let mut y = ay + 18.0;
    if y + height > win_h - 4.0 && ay - height - 6.0 >= 4.0 {
        y = ay - height - 6.0;
    }
    y = y.min((win_h - height - 4.0).max(4.0)).max(4.0);
    let r = Rect::new(x, y, width, height);
    ui.panel_shadow(r, 4.0);
    ui.fill_rrect(r, 4.0, ui.st.palette.surface);
    ui.stroke_rrect(r, 4.0, ui.st.palette.border, 1.0);
    for (i, line) in lines.iter().enumerate() {
        let row = Rect::new(r.x, r.y + 6.0 + i as f64 * line_h, r.w, line_h);
        ui.text(
            r.x + 8.0,
            ui.line_top(row, font),
            line,
            FontKind::Sans,
            font,
            ui.st.palette.text,
        );
    }
}

fn draw_tooltip(ui: &mut Ui, label: &str, btn: Rect) {
    let tw = ui.measure(label, FontKind::Sans, 12.0) + 14.0;
    let r = Rect::new(btn.x, btn.bottom() + 4.0, tw, 22.0);
    ui.panel_shadow(r, 4.0);
    ui.fill_rrect(r, 4.0, ui.st.palette.surface);
    ui.stroke_rrect(r, 4.0, ui.st.palette.border, 1.0);
    ui.text(
        r.x + 7.0,
        ui.line_top(r, 12.0),
        label,
        FontKind::Sans,
        12.0,
        ui.st.palette.text,
    );
}

fn draw_tool_icon(ui: &Ui, icon: ToolIcon, r: Rect, rgb: crate::ui::Rgb) {
    use std::f64::consts::{FRAC_PI_2, TAU};
    let ctx = &ui.ctx;
    let _ = ctx.save();
    ctx.new_path();
    ctx.set_source_rgb(rgb.0, rgb.1, rgb.2);
    ctx.set_line_width(1.25);
    ctx.set_line_cap(cairo::LineCap::Round);
    ctx.set_line_join(cairo::LineJoin::Round);
    let cx = r.x + r.w / 2.0;
    let cy = r.y + r.h / 2.0;
    match icon {
        ToolIcon::New => {
            ctx.rectangle(cx - 5.0, cy - 7.0, 10.0, 14.0);
            let _ = ctx.stroke();
            ctx.move_to(cx, cy - 3.0);
            ctx.line_to(cx, cy + 3.0);
            ctx.move_to(cx - 3.0, cy);
            ctx.line_to(cx + 3.0, cy);
            let _ = ctx.stroke();
        }
        ToolIcon::Open => {
            ctx.move_to(cx - 7.0, cy + 5.0);
            ctx.line_to(cx - 7.0, cy - 5.0);
            ctx.line_to(cx - 2.0, cy - 5.0);
            ctx.line_to(cx, cy - 2.5);
            ctx.line_to(cx + 7.0, cy - 2.5);
            ctx.line_to(cx + 7.0, cy + 5.0);
            ctx.close_path();
            let _ = ctx.stroke();
            ctx.move_to(cx - 7.0, cy + 5.0);
            ctx.line_to(cx - 4.5, cy + 0.5);
            ctx.line_to(cx + 8.5, cy + 0.5);
            ctx.line_to(cx + 7.0, cy + 5.0);
            let _ = ctx.stroke();
        }
        ToolIcon::Save => {
            ctx.rectangle(cx - 6.0, cy - 6.5, 12.0, 13.0);
            let _ = ctx.stroke();
            ctx.rectangle(cx - 3.0, cy - 6.5, 6.0, 4.5);
            let _ = ctx.stroke();
            ctx.rectangle(cx - 3.5, cy + 1.0, 7.0, 5.5);
            let _ = ctx.stroke();
        }
        ToolIcon::SaveAs => {
            // Floppy (like Save) shifted up-left, plus a pencil:
            // "save to a new place", not a checkbox.
            ctx.rectangle(cx - 8.5, cy - 8.0, 9.0, 9.5);
            let _ = ctx.stroke();
            ctx.rectangle(cx - 6.0, cy - 8.0, 4.0, 3.0);
            let _ = ctx.stroke();
            ctx.rectangle(cx - 6.5, cy - 0.8, 5.0, 2.0);
            let _ = ctx.stroke();
            // Filled pencil along the 45-degree diagonal: tapered
            // body and a diamond tip.
            ctx.move_to(cx + 3.8, cy + 6.6);
            ctx.line_to(cx + 8.4, cy + 2.0);
            ctx.line_to(cx + 6.2, cy - 0.2);
            ctx.line_to(cx + 1.6, cy + 4.4);
            ctx.close_path();
            let _ = ctx.fill();
            ctx.move_to(cx + 0.3, cy + 7.0);
            ctx.line_to(cx + 3.8, cy + 6.6);
            ctx.line_to(cx + 1.6, cy + 4.4);
            ctx.close_path();
            let _ = ctx.fill();
        }
        ToolIcon::Close => {
            ctx.move_to(cx - 5.0, cy - 5.0);
            ctx.line_to(cx + 5.0, cy + 5.0);
            ctx.move_to(cx + 5.0, cy - 5.0);
            ctx.line_to(cx - 5.0, cy + 5.0);
            let _ = ctx.stroke();
        }
        ToolIcon::Cut => {
            ctx.move_to(cx - 4.0, cy - 6.0);
            ctx.line_to(cx + 4.0, cy + 1.0);
            ctx.move_to(cx + 4.0, cy - 6.0);
            ctx.line_to(cx - 4.0, cy + 1.0);
            let _ = ctx.stroke();
            ctx.arc(cx - 4.5, cy + 4.0, 2.2, 0.0, TAU);
            let _ = ctx.stroke();
            ctx.arc(cx + 4.5, cy + 4.0, 2.2, 0.0, TAU);
            let _ = ctx.stroke();
        }
        ToolIcon::Copy => {
            ctx.rectangle(cx - 6.5, cy - 6.5, 8.5, 10.0);
            let _ = ctx.stroke();
            ctx.rectangle(cx - 2.0, cy - 2.0, 8.5, 10.0);
            let _ = ctx.stroke();
        }
        ToolIcon::Paste => {
            ctx.rectangle(cx - 5.0, cy - 5.5, 10.0, 12.5);
            let _ = ctx.stroke();
            ctx.rectangle(cx - 2.5, cy - 7.5, 5.0, 3.0);
            let _ = ctx.stroke();
            ctx.move_to(cx - 2.5, cy - 0.5);
            ctx.line_to(cx + 2.5, cy - 0.5);
            ctx.move_to(cx - 2.5, cy + 2.5);
            ctx.line_to(cx + 2.5, cy + 2.5);
            let _ = ctx.stroke();
        }
        ToolIcon::Undo | ToolIcon::Redo => {
            let dir = if icon == ToolIcon::Undo { -1.0 } else { 1.0 };
            ctx.move_to(cx + dir * 5.0, cy - 3.5);
            ctx.line_to(cx - dir * 3.0, cy - 3.5);
            ctx.line_to(cx - dir * 3.0, cy + 4.0);
            ctx.line_to(cx + dir * 4.0, cy + 4.0);
            let _ = ctx.stroke();
            ctx.move_to(cx - dir * 1.0, cy - 6.5);
            ctx.line_to(cx - dir * 4.0, cy - 3.5);
            ctx.line_to(cx - dir * 1.0, cy - 0.5);
            let _ = ctx.stroke();
        }
        ToolIcon::Find | ToolIcon::Replace => {
            ctx.arc(cx - 1.0, cy - 1.0, 4.3, 0.0, TAU);
            let _ = ctx.stroke();
            // Start outside the rim so the round cap does not poke
            // through the glass.
            ctx.move_to(cx + 2.6, cy + 2.6);
            ctx.line_to(cx + 6.2, cy + 6.2);
            let _ = ctx.stroke();
            if icon == ToolIcon::Replace {
                // A small right arrow inside the glass: "search and
                // replace", clearly not a zoom-out minus.
                ctx.move_to(cx - 4.0, cy - 1.0);
                ctx.line_to(cx + 1.5, cy - 1.0);
                ctx.move_to(cx - 1.0, cy - 3.0);
                ctx.line_to(cx + 1.5, cy - 1.0);
                ctx.move_to(cx - 1.0, cy + 1.0);
                ctx.line_to(cx + 1.5, cy - 1.0);
                let _ = ctx.stroke();
            }
        }
        ToolIcon::ZoomIn | ToolIcon::ZoomOut => {
            ctx.arc(cx - 1.0, cy - 1.0, 4.3, 0.0, TAU);
            let _ = ctx.stroke();
            ctx.move_to(cx + 2.6, cy + 2.6);
            ctx.line_to(cx + 6.2, cy + 6.2);
            let _ = ctx.stroke();
            ctx.move_to(cx - 3.5, cy - 1.0);
            ctx.line_to(cx + 1.5, cy - 1.0);
            if icon == ToolIcon::ZoomIn {
                ctx.move_to(cx - 1.0, cy - 3.5);
                ctx.line_to(cx - 1.0, cy + 1.5);
            }
            let _ = ctx.stroke();
        }
        ToolIcon::Wrap => {
            ctx.move_to(cx - 6.0, cy - 4.0);
            ctx.line_to(cx + 2.0, cy - 4.0);
            ctx.arc(cx + 2.0, cy - 0.5, 3.5, -FRAC_PI_2, FRAC_PI_2);
            ctx.line_to(cx - 6.0, cy + 3.0);
            let _ = ctx.stroke();
            ctx.move_to(cx - 3.0, cy + 0.5);
            ctx.line_to(cx - 6.0, cy + 3.0);
            ctx.line_to(cx - 3.0, cy + 5.5);
            let _ = ctx.stroke();
        }
        ToolIcon::SplitH | ToolIcon::SplitV => {
            ctx.rectangle(cx - 6.5, cy - 5.5, 13.0, 11.0);
            let _ = ctx.stroke();
            if icon == ToolIcon::SplitH {
                ctx.move_to(cx, cy - 5.5);
                ctx.line_to(cx, cy + 5.5);
            } else {
                ctx.move_to(cx - 6.5, cy);
                ctx.line_to(cx + 6.5, cy);
            }
            let _ = ctx.stroke();
        }
    }
    let _ = ctx.restore();
}

// ---------------------------------------------------------------- find bar

/// Hit list of Find in Files: one clickable row per match.
fn draw_find_results(ui: &mut Ui, find: &mut FindState, r: Rect, actions: &mut Vec<Action>) {
    ui.fill(r, ui.st.palette.panel);
    ui.hline(r.x, r.right(), r.y + 0.5, ui.st.palette.border);
    let row_h = 18.0;
    if r.contains(ui.st.pointer.0, ui.st.pointer.1) && ui.st.wheel != 0 {
        find.hits_scroll += ui.st.wheel as f64 * row_h * 3.0;
        ui.st.wheel = 0;
    }
    let max = (find.hits.len() as f64 * row_h - r.h).max(0.0);
    find.hits_scroll = find.hits_scroll.clamp(0.0, max);
    let first = (find.hits_scroll / row_h).floor() as usize;
    let count = (r.h / row_h).floor() as usize;
    for i in first..(first + count).min(find.hits.len()) {
        let hit = &find.hits[i];
        let rr = Rect::new(r.x, r.y + (i - first) as f64 * row_h, r.w, row_h);
        if ui.hovered(rr) {
            ui.fill(rr, ui.st.palette.button_hover);
        }
        let label = format!(
            "{}:{}: {}",
            short_path(&hit.path.to_string_lossy(), 36),
            hit.line + 1,
            hit.text.trim()
        );
        let shown = elide(ui, &label, FontKind::Sans, 12.0, r.w - 16.0);
        ui.text(
            8.0,
            ui.line_top(rr, 12.0),
            &shown,
            FontKind::Sans,
            12.0,
            ui.st.palette.text,
        );
        if ui.clickable(&format!("hit-{i}"), rr) {
            actions.push(Action::OpenHit(i));
        }
    }
}

fn draw_find_bar(
    ui: &mut Ui,
    find: &mut FindState,
    r: Rect,
    actions: &mut Vec<Action>,
    match_count: usize,
) {
    ui.fill(r, ui.st.palette.window);
    ui.hline(r.x, r.right(), r.y + 0.5, ui.st.palette.border);
    let y = r.y + 6.0;
    ui.text(
        8.0,
        ui.line_top(Rect::new(0.0, y, 40.0, 24.0), 13.0),
        "Find:",
        FontKind::Sans,
        13.0,
        ui.st.palette.text,
    );
    // Fields start after the widest row label: "Replace:" at 13pt
    // is wider than the old fixed 56px column and was overdrawn by
    // its field.
    let field_x =
        8.0 + ui.measure("Replace:", FontKind::Sans, 13.0).max(ui.measure(
            "Find:",
            FontKind::Sans,
            13.0,
        )) + 8.0;
    let f = Rect::new(field_x, y, 200.0, 24.0);
    let q_out = ui.text_field("find_q", f, &mut find.query, true);
    if q_out == FieldOutcome::Submitted {
        actions.push(if find.in_files {
            Action::RunFindInFiles
        } else {
            Action::FindNext
        });
    } else if q_out == FieldOutcome::Cancelled {
        actions.push(Action::CloseFind);
    }
    // Size each checkbox from its measured label (box at +1, text
    // at +20): fixed widths let "Match case"/"Whole word" overflow
    // into the next checkbox.
    let mut x = f.right() + 8.0;
    let w_case = 20.0 + ui.measure("Match case", FontKind::Sans, 13.0);
    ui.checkbox(
        "find_case",
        Rect::new(x, y, w_case, 24.0),
        "Match case",
        &mut find.match_case,
    );
    x += w_case + 10.0;
    let w_word = 20.0 + ui.measure("Whole word", FontKind::Sans, 13.0);
    ui.checkbox(
        "find_word",
        Rect::new(x, y, w_word, 24.0),
        "Whole word",
        &mut find.whole_word,
    );
    x += w_word + 10.0;
    let w_files = 20.0 + ui.measure("In files", FontKind::Sans, 13.0);
    let was_in_files = find.in_files;
    ui.checkbox(
        "find_in_files",
        Rect::new(x, y, w_files, 24.0),
        "In files",
        &mut find.in_files,
    );
    if find.in_files != was_in_files {
        if find.in_files {
            find.replace = false;
        } else {
            find.hits.clear();
            find.hits_scroll = 0.0;
        }
    }
    x += w_files + 10.0;
    if ui.button("find_prev", Rect::new(x, y, 72.0, 24.0), "Previous", true) {
        actions.push(Action::FindPrev);
    }
    x += 78.0;
    if ui.button("find_next", Rect::new(x, y, 60.0, 24.0), "Next", true) {
        actions.push(Action::FindNext);
    }
    x += 66.0;
    if !find.query.is_empty() {
        let label = if match_count >= 2000 {
            format!("{match_count}+ matches")
        } else if match_count == 1 {
            "1 match".to_string()
        } else {
            format!("{match_count} matches")
        };
        ui.text(
            x + 6.0,
            ui.line_top(Rect::new(0.0, y, 120.0, 24.0), 12.0),
            &label,
            FontKind::Sans,
            12.0,
            ui.st.palette.text_dim,
        );
    }
    if ui.button(
        "find_close",
        Rect::new(r.right() - 30.0, y, 22.0, 24.0),
        "×",
        true,
    ) {
        actions.push(Action::CloseFind);
    }
    if find.in_files {
        let y2 = y + 30.0;
        ui.text(
            8.0,
            ui.line_top(Rect::new(0.0, y2, 60.0, 24.0), 13.0),
            "Dir:",
            FontKind::Sans,
            13.0,
            ui.st.palette.text,
        );
        let f2 = Rect::new(field_x, y2, 420.0, 24.0);
        match ui.text_field("find_dir", f2, &mut find.dir, true) {
            FieldOutcome::Cancelled => actions.push(Action::CloseFind),
            FieldOutcome::Submitted => actions.push(Action::RunFindInFiles),
            _ => {}
        }
        if ui.button(
            "find_all",
            Rect::new(f2.right() + 8.0, y2, 90.0, 24.0),
            "Find All",
            true,
        ) {
            actions.push(Action::RunFindInFiles);
        }
    } else if find.replace {
        let y2 = y + 30.0;
        ui.text(
            8.0,
            ui.line_top(Rect::new(0.0, y2, 60.0, 24.0), 13.0),
            "Replace:",
            FontKind::Sans,
            13.0,
            ui.st.palette.text,
        );
        let f2 = Rect::new(field_x, y2, 240.0, 24.0);
        let r_out = ui.text_field("find_r", f2, &mut find.replacement, true);
        if r_out == FieldOutcome::Submitted {
            actions.push(Action::ReplaceOne);
        } else if r_out == FieldOutcome::Cancelled {
            actions.push(Action::CloseFind);
        }
        let mut x = f2.right() + 8.0;
        if ui.button("repl_one", Rect::new(x, y2, 80.0, 24.0), "Replace", true) {
            actions.push(Action::ReplaceOne);
        }
        x += 86.0;
        if ui.button(
            "repl_all",
            Rect::new(x, y2, 100.0, 24.0),
            "Replace All",
            true,
        ) {
            actions.push(Action::ReplaceAll);
        }
    }
}

// ---------------------------------------------------------------- context menu

fn draw_ctx_menu(
    ui: &mut Ui,
    menu: &mut Option<CtxMenu>,
    actions: &mut Vec<Action>,
    w: f64,
    h: f64,
) {
    let Some(m) = menu.as_mut() else { return };
    let item_h = 24.0;
    let r = ctx_menu_rect(m, w, h);
    ui.block_press(r);
    ui.set_cursor(r, CursorKind::Default);
    ui.panel_shadow(r, 6.0);
    ui.fill_rrect(r, 6.0, ui.st.palette.surface);
    ui.stroke_rrect(r, 6.0, ui.st.palette.border, 1.0);
    // The rect is pre-registered as a press block before the editor
    // draws (see draw_frame), so the menu's own items must claim with
    // priority to still receive the click.
    let saved = ui.st.claim_priority;
    ui.st.claim_priority = true;
    let mut iy = r.y + 4.0;
    let mut chosen: Option<Action> = None;
    for (idx, item) in m.items.iter().enumerate() {
        match item {
            CtxItem::Sep => {
                ui.hline(r.x + 12.0, r.right() - 12.0, iy + 4.5, ui.st.palette.border);
                iy += 9.0;
            }
            CtxItem::Act {
                label,
                action,
                enabled,
            } => {
                let ir = Rect::new(r.x + 4.0, iy, r.w - 8.0, item_h - 2.0);
                let hov = *enabled && ui.hovered(ir);
                if hov {
                    ui.fill_rrect(ir, 4.0, ui.st.palette.sel_bg);
                }
                let fg = if !*enabled {
                    ui.st.palette.text_dim
                } else if hov {
                    ui.st.palette.on_accent
                } else {
                    ui.st.palette.text
                };
                ui.text(
                    ir.x + 10.0,
                    ui.line_top(ir, 13.0),
                    label,
                    FontKind::Sans,
                    13.0,
                    fg,
                );
                if *enabled && ui.pressed(&format!("ctx-{idx}"), ir) {
                    chosen = Some(action.clone());
                }
                iy += item_h;
            }
        }
    }
    ui.st.claim_priority = saved;
    if let Some(a) = chosen {
        actions.push(a);
        *menu = None;
        return;
    }
    // A press anywhere else closes it (the click also does its own job).
    if let Some((px, py)) = ui.st.press {
        if !r.contains(px, py) {
            *menu = None;
        }
    }
}

/// Screen rect of a context menu clamped to the window. Shared with
/// the pre-draw press block so the menu wins clicks over the editor
/// drawn beneath it.
/// The sidebar's resize band: 6px tall full-height strip centered
/// on its right border.
fn sidebar_edge_rect(sr: Rect) -> Rect {
    Rect::new(sr.right() - 3.0, sr.y, 6.0, sr.h)
}

fn ctx_menu_rect(m: &CtxMenu, w: f64, h: f64) -> Rect {
    let item_h = 24.0;
    let width = 220.0;
    let height: f64 = m
        .items
        .iter()
        .map(|i| match i {
            CtxItem::Sep => 9.0,
            _ => item_h,
        })
        .sum::<f64>()
        + 8.0;
    let x = m.x.min(w - width - 4.0).max(4.0);
    let y = m.y.min(h - height - 4.0).max(4.0);
    Rect::new(x, y, width, height)
}

// ---------------------------------------------------------------- status bar
fn draw_status_bar(ui: &mut Ui, app: &App, r: Rect) {
    ui.fill(r, ui.st.palette.panel);
    ui.hline(r.x, r.right(), r.y + 0.5, ui.st.palette.border);
    let Some(pane) = app.panes.get(app.active_pane) else {
        return;
    };
    let Some(tab) = pane.tabs.get(pane.active) else {
        return;
    };
    let doc = tab.doc(&app.docs);
    let mut parts = vec![format!(
        "Ln {}, Col {}",
        doc.caret.line + 1,
        doc.caret.col + 1
    )];
    if let Some((lo, hi)) = doc.selection_range() {
        // Char offsets instead of slicing the selection: a select-all on
        // a big document must not allocate the whole text every frame.
        let chars = doc.buffer.offset(hi).saturating_sub(doc.buffer.offset(lo));
        parts.push(format!("Sel {chars}"));
    }
    parts.push(format!("{} lines", doc.len_lines()));
    parts.push(doc.encoding.label().to_string());
    parts.push(doc.line_ending.label().to_string());
    if doc.readonly {
        parts.push("READ-ONLY".to_string());
    }
    if tab.large {
        parts.push("LARGE".to_string());
    }
    let lang = tab
        .lang
        .unwrap_or_else(|| crate::syntax::detect(doc.path.as_deref()));
    if lang != crate::syntax::Lang::Plain {
        parts.push(lang.name().to_string());
    }
    if let Some(uri) = doc_uri(doc) {
        let diags = app.lsp.diagnostics_for(&uri);
        let (mut errors, mut warnings) = (0usize, 0usize);
        for d in diags {
            match d.severity {
                waypad_core::lsp::Severity::Error => errors += 1,
                waypad_core::lsp::Severity::Warning => warnings += 1,
                _ => {}
            }
        }
        if errors > 0 || warnings > 0 {
            let mut labels = Vec::new();
            if errors > 0 {
                labels.push(format!("{errors} err"));
            }
            if warnings > 0 {
                labels.push(format!("{warnings} warn"));
            }
            parts.push(labels.join(", "));
        } else if app.lsp.has_server_for(&uri) {
            parts.push("LSP".to_string());
        }
    }
    if doc.cursor_count() > 1 {
        parts.push(format!("{} cursors", doc.cursor_count()));
    }
    if doc.dirty {
        parts.push("Modified".to_string());
    }
    let mut text = parts.join("  |  ");
    let y = ui.line_top(r, 12.0);
    // The brand is right-aligned, so at narrow widths it would draw
    // over the status parts. Info wins: drop the brand first, and
    // ellipsize the parts only when even that does not fit.
    let brand = "Waypad";
    let bw = ui.measure(brand, FontKind::Sans, 12.0);
    let tw = ui.measure(&text, FontKind::Sans, 12.0);
    let show_brand = 10.0 + tw + bw + 16.0 <= r.w;
    if !show_brand && 10.0 + tw > r.w - 6.0 {
        let avail = (r.w - 16.0).max(20.0);
        while text.len() > 1 && ui.measure(&text, FontKind::Sans, 12.0) > avail {
            text.pop();
        }
        text.push('…');
    }
    ui.text(10.0, y, &text, FontKind::Sans, 12.0, ui.st.palette.text_dim);
    if show_brand {
        ui.text(
            r.right() - bw - 10.0,
            y,
            brand,
            FontKind::Sans,
            12.0,
            ui.st.palette.text_dim,
        );
    }
}

// ---------------------------------------------------------------- menus

fn menu_action(path: &[String]) -> Option<Action> {
    let menu = path.first()?.as_str();
    let item = path.last()?.as_str();
    Some(match (menu, item) {
        ("File", "New") => Action::NewTabIn(usize::MAX),
        ("File", "New Window") => Action::NewWindow,
        ("File", "Close Window") => Action::CloseWindow,
        ("File", "Open...") => Action::Open,
        ("File", "Open Folder...") => Action::OpenFolder,
        ("Goto", "Quick Open...") => Action::QuickOpen,
        ("File", "Save") => Action::Save,
        ("File", "Save As...") => Action::SaveAs,
        ("File", "Reload from Disk") => Action::Reload,
        ("File", "Save All") => Action::SaveAll,
        ("File", "Save a Copy...") => Action::SaveCopy,
        ("View", "Show Sidebar") => Action::ToggleSidebar,
        ("View", "Next Pane") => Action::NextPane,
        ("View", "Previous Pane") => Action::PrevPane,
        ("File", "Close Tab") => Action::CloseActiveTab,
        ("File", "Reopen Closed Tab") => Action::ReopenClosedTab,
        ("File", "Exit") => Action::Quit,
        ("Edit", "Undo") => Action::Undo,
        ("Edit", "Redo") => Action::Redo,
        ("Edit", "Cut") => Action::Cut,
        ("Edit", "Copy") => Action::Copy,
        ("Edit", "Paste") => Action::Paste,
        ("Edit", "Select All") => Action::SelectAll,
        ("Edit", "Select Next Occurrence") => Action::NextOccurrence,
        ("Edit", "Duplicate Line") => Action::DuplicateLine,
        ("Edit", "Delete Line") => Action::DeleteLine,
        ("Edit", "Move Line Up") => Action::MoveLineUp,
        ("Edit", "Move Line Down") => Action::MoveLineDown,
        ("Edit", "Uppercase") => Action::UpperCase,
        ("Edit", "Lowercase") => Action::LowerCase,
        ("Edit", "Toggle Comment") => Action::ToggleComment,
        ("Goto", "Go to Matching Bracket") => Action::GotoBracket,
        ("Goto", "Go to Definition") => Action::GotoDefinition,
        ("Goto", "Find All References") => Action::FindReferences,
        ("Goto", "Show Hover") => Action::ShowHover,
        ("View", "LSP") => Action::ToggleLsp,
        ("Goto", "Toggle Bookmark") => Action::ToggleBookmark,
        ("Goto", "Next Bookmark") => Action::NextBookmark,
        ("Goto", "Previous Bookmark") => Action::PrevBookmark,
        ("Edit", "Join Lines") => Action::JoinLines,
        ("Edit", "Remove Empty Lines") => Action::RemoveEmptyLines,
        ("Edit", "Remove Duplicate Lines") => Action::RemoveDuplicateLines,
        ("Edit", "Sort Lines Ascending") => Action::SortAsc,
        ("Edit", "Sort Lines Descending") => Action::SortDesc,
        ("Edit", "Trim Trailing Whitespace") => Action::TrimWhitespace,
        ("Edit", "Tabs to Spaces (Indent)") => Action::IndentToSpaces,
        ("Edit", "Spaces to Tabs (Indent)") => Action::IndentToTabs,
        // The EOL Conversion and Tab Width submenu entries are matched
        // by their (unique) labels.
        ("Edit", "Unix (LF)") => Action::SetLineEnding(LineEnding::Lf),
        ("Edit", "Windows (CRLF)") => Action::SetLineEnding(LineEnding::Crlf),
        ("Edit", "Macintosh (CR)") => Action::SetLineEnding(LineEnding::Cr),
        ("View", "2") => Action::SetTabWidth(2),
        ("View", "4") => Action::SetTabWidth(4),
        ("View", "8") => Action::SetTabWidth(8),
        ("Edit", "Insert Date/Time") => Action::InsertDateTime,
        ("Edit", "Document Statistics") => Action::DocStats,
        ("Edit", "Find...") => Action::Find,
        ("Edit", "Replace...") => Action::Replace,
        ("Edit", "Replace All in All Documents") => Action::ReplaceAllDocs,
        ("Goto", "Go to Line...") => Action::Goto,
        ("View", "Split Right") => Action::SplitRow,
        ("View", "Split Down") => Action::SplitColumn,
        ("View", "Close Pane (merge)") => Action::ClosePane,
        ("View", "Line Numbers") => Action::ToggleLineNumbers,
        ("View", "Word Wrap") => Action::ToggleWordWrap,
        ("View", "Indent Guides") => Action::ToggleIndentGuides,
        ("View", "Show Whitespace") => Action::ToggleWhitespace,
        ("View", "Dark Theme") => Action::ToggleTheme,
        ("View", "Zoom In") => Action::ZoomIn,
        ("View", "Zoom Out") => Action::ZoomOut,
        ("View", "Reset Zoom") => Action::ResetZoom,
        ("View", "Increase Sidebar Font") => Action::SidebarFontIn,
        ("View", "Decrease Sidebar Font") => Action::SidebarFontOut,
        ("View", "Reset Sidebar Font") => Action::SidebarFontReset,
        ("Tabs", "Next Tab") => Action::NextTab,
        ("Tabs", "Previous Tab") => Action::PrevTab,
        ("Tabs", "Move to Other View") => Action::MoveTabOther,
        ("Tabs", "Mirror to Other View") => Action::MirrorToOtherView,
        ("Encoding", "UTF-8") => Action::SetEncoding(waypad_core::Encoding::Utf8),
        ("Encoding", "UTF-16 LE") => Action::SetEncoding(waypad_core::Encoding::Utf16Le),
        ("Encoding", "UTF-16 BE") => Action::SetEncoding(waypad_core::Encoding::Utf16Be),
        ("Encoding", "ISO-8859-1") => Action::SetEncoding(waypad_core::Encoding::Latin1),
        ("Help", "About Waypad") => Action::About,
        _ => return None,
    })
}

// ---------------------------------------------------------------- dialogs

/// Human-readable file size for the picker list ("936 B", "1.2K",
/// "65K", "2.0M"). Binary units, at most one decimal.
fn format_size(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else if v >= 100.0 || v.fract() == 0.0 {
        format!("{v:.0}{}", UNITS[u])
    } else {
        format!("{v:.1}{}", UNITS[u])
    }
}

/// In-app file browser (open / save as / save a copy). Uses the
/// toolkit's dialog frame; the list is a clipped, wheel-scrollable
/// column of rows.
fn draw_file_picker(ui: &mut Ui, dlg: &mut Dialog, win: Rect) -> DialogAction {
    let Dialog::FilePicker {
        picker,
        mode,
        target,
        name,
        list_scroll,
        close_after,
        suppress_double,
    } = dlg
    else {
        return DialogAction::None;
    };
    let (title, ok_label) = match mode {
        FileMode::Open => ("Open File", "Open"),
        FileMode::OpenFolder => ("Open Folder", "Open"),
        FileMode::SaveAs => ("Save As", "Save"),
        FileMode::SaveCopy => ("Save a Copy", "Save"),
    };
    let (content, closed) = ui.dialog(win, title, 560.0, 480.0);
    if closed {
        return DialogAction::Close;
    }
    let mut action = DialogAction::None;
    ui.text(
        content.x,
        content.y,
        &picker.dir.display().to_string(),
        FontKind::Sans,
        12.0,
        ui.st.palette.text_dim,
    );
    // Column headers: clicking Name or Size sorts by that column,
    // clicking the active column again flips the direction. With
    // nothing chosen the list keeps the raw directory order.
    let header_h = 18.0;
    let header = Rect::new(content.x, content.y + 20.0, content.w, header_h);
    let size_col_w = 92.0;
    let name_head = Rect::new(header.x, header.y, header.w - size_col_w, header_h);
    let size_head = Rect::new(header.right() - size_col_w, header.y, size_col_w, header_h);
    let mut sort_click = None;
    for (field, rect, label) in [
        (waypad_core::filepicker::SortField::Name, name_head, "Name"),
        (waypad_core::filepicker::SortField::Size, size_head, "Size"),
    ] {
        let active = picker.sort_field == Some(field);
        let (kind, fg) = if active {
            (FontKind::SansBold, ui.st.palette.text)
        } else {
            (FontKind::Sans, ui.st.palette.text_dim)
        };
        let tw = ui.measure(label, kind, 12.0);
        let tx = if field == waypad_core::filepicker::SortField::Size {
            rect.right() - 8.0 - tw
        } else {
            rect.x + 10.0
        };
        ui.text(tx, ui.line_top(rect, 12.0), label, kind, 12.0, fg);
        if active {
            // Small triangle past the label. Drawn as a path: the
            // ▲/▼ glyphs are missing from some toy-font faces.
            let cx = tx + tw + 6.0;
            let cy = rect.y + rect.h / 2.0;
            let (apex, base) = if picker.sort_ascending {
                (cy - 3.0, cy + 3.0)
            } else {
                (cy + 3.0, cy - 3.0)
            };
            ui.ctx.set_source_rgb(fg.0, fg.1, fg.2);
            ui.ctx.move_to(cx, apex);
            ui.ctx.line_to(cx - 4.0, base);
            ui.ctx.line_to(cx + 4.0, base);
            ui.ctx.close_path();
            let _ = ui.ctx.fill();
        }
        if ui.pressed(&format!("fp-sort-{label}"), rect) {
            sort_click = Some(field);
        }
    }
    ui.hline(
        header.x,
        header.right(),
        header.bottom() - 0.5,
        ui.st.palette.border,
    );
    let list = Rect::new(
        header.x,
        header.bottom() + 4.0,
        content.w,
        (content.h - 20.0 - header_h - 4.0 - 72.0).max(40.0),
    );
    ui.fill_rrect(list, 4.0, ui.st.palette.field_bg);
    ui.stroke_rrect(list, 4.0, ui.st.palette.border, 1.0);
    let row_h = 20.0;
    let rows = (list.h / row_h).floor().max(1.0) as usize;
    let max_scroll = (picker.entries.len().saturating_sub(rows)) as f64 * row_h;
    if ui.hovered(list) && ui.st.wheel != 0 {
        // Positive wheel = scroll down (later entries).
        *list_scroll = (*list_scroll + ui.st.wheel as f64 * row_h * 3.0).clamp(0.0, max_scroll);
    }
    *list_scroll = list_scroll.clamp(0.0, max_scroll);
    let mut clicked = None;
    ui.ctx.save();
    ui.ctx
        .rectangle(list.x + 1.0, list.y + 1.0, list.w - 2.0, list.h - 2.0);
    let _ = ui.ctx.clip();
    let first = (*list_scroll / row_h) as usize;
    for i in first..picker.entries.len().min(first + rows + 1) {
        let e = picker.entries[i].clone();
        let ry = list.y + 1.0 + i as f64 * row_h - *list_scroll;
        let rr = Rect::new(list.x + 2.0, ry, list.w - 4.0, row_h);
        let sel = picker.selected == Some(i);
        if sel {
            ui.fill_rrect(rr, 3.0, ui.st.palette.sel_bg);
        } else if ui.hovered(rr) {
            ui.fill_rrect(rr, 3.0, ui.st.palette.button_hover);
        }
        let mut label = if e.is_dir {
            format!("{}/", e.name)
        } else {
            e.name.clone()
        };
        // Size of the visible row only: listing never stats files.
        let size_s = if e.is_dir {
            String::new()
        } else {
            format_size(
                std::fs::metadata(picker.dir.join(&e.name))
                    .map(|m| m.len())
                    .unwrap_or(0),
            )
        };
        let size_w = ui.measure(&size_s, FontKind::Sans, 12.0);
        // Keep the name clear of the size column.
        let max_w = rr.w - 16.0 - size_w - 6.0;
        if ui.measure(&label, FontKind::Sans, 13.0) > max_w {
            while label.len() > 1 && ui.measure(&label, FontKind::Sans, 13.0) > max_w {
                label.pop();
            }
            label.push('…');
        }
        let fg = if sel {
            ui.st.palette.on_accent
        } else {
            ui.st.palette.text
        };
        ui.text(
            rr.x + 8.0,
            ui.line_top(rr, 13.0),
            &label,
            FontKind::Sans,
            13.0,
            fg,
        );
        if !size_s.is_empty() {
            ui.text(
                rr.right() - 8.0 - size_w,
                ui.line_top(rr, 12.0),
                &size_s,
                FontKind::Sans,
                12.0,
                fg,
            );
        }
        if ui.pressed(&format!("fp-row-{i}"), rr) {
            clicked = Some(i);
        }
    }
    let _ = ui.ctx.restore();
    if let Some(err) = &picker.error {
        ui.text(
            list.x + 8.0,
            list.y + 6.0,
            err,
            FontKind::Sans,
            12.0,
            ui.st.palette.text_dim,
        );
    }
    if let Some(i) = clicked {
        // The second press of a double-click that navigated a
        // directory lands on a row of the new listing: swallow it.
        if *suppress_double && ui.st.press_double {
            *suppress_double = false;
        } else {
            *suppress_double = false;
            picker.selected = Some(i);
            let e = picker.entries[i].clone();
            if e.is_dir {
                picker.activate(i);
                *list_scroll = 0.0;
                *suppress_double = true;
            } else {
                *name = e.name.clone();
                // Double-click opens straight away (Open mode only:
                // in Save modes a double-click must not overwrite a
                // file without the user pressing Save deliberately).
                if ui.st.press_double && *mode == FileMode::Open {
                    return DialogAction::FileChosen {
                        path: picker.dir.join(&e.name),
                        mode: *mode,
                        target: *target,
                        close_after: *close_after,
                    };
                }
            }
        }
    }
    // Applied after the row click above: sorting reorders entries,
    // so the clicked index must be consumed first.
    if let Some(field) = sort_click {
        picker.set_sort(field);
    }
    // Keyboard navigation: plain Up/Down move the list selection
    // (a single-line field has no use for them), clamped to the
    // list and scrolled into view. The name field is synced to the
    // selected entry, so Enter submits it through the field below
    // exactly like a mouse selection; key repeat drives held keys.
    let mut nav: i32 = 0;
    ui.st.keys.retain(|k| {
        if !k.ctrl && !k.shift && k.sym == xkbcommon::xkb::keysyms::KEY_Up {
            nav -= 1;
            false
        } else if !k.ctrl && !k.shift && k.sym == xkbcommon::xkb::keysyms::KEY_Down {
            nav += 1;
            false
        } else {
            true
        }
    });
    if nav != 0 && !picker.entries.is_empty() {
        let last = picker.entries.len() as i32 - 1;
        let cur = match picker.selected {
            Some(i) => i as i32 + nav,
            None => {
                if nav > 0 {
                    0
                } else {
                    last
                }
            }
        };
        let idx = cur.clamp(0, last) as usize;
        picker.selected = Some(idx);
        *name = picker.entries[idx].name.clone();
        let top = idx as f64 * row_h;
        if top < *list_scroll {
            *list_scroll = top;
        } else if top + row_h > *list_scroll + list.h {
            *list_scroll = top + row_h - list.h;
        }
        *list_scroll = list_scroll.clamp(0.0, max_scroll);
    }
    let fr = Rect::new(
        content.x + 84.0,
        content.bottom() - 62.0,
        content.w - 84.0,
        26.0,
    );
    ui.text(
        content.x,
        ui.line_top(fr, 13.0),
        "File name:",
        FontKind::Sans,
        13.0,
        ui.st.palette.text,
    );
    if *mode != FileMode::OpenFolder && ui.st.focus.is_none() {
        ui.st.focus = Some("fp_name".to_string());
    }
    let out = ui.text_field("fp_name", fr, name, true);
    // The picker returns before the generic dialog key drain, so
    // Escape must be handled here: the field reports it as Cancelled,
    // and with no focused field (Open Folder) the key is still queued.
    if out == FieldOutcome::Cancelled {
        return DialogAction::Close;
    }
    if ui
        .st
        .keys
        .iter()
        .any(|k| k.sym == xkbcommon::xkb::keysyms::KEY_Escape)
    {
        ui.st
            .keys
            .retain(|k| k.sym != xkbcommon::xkb::keysyms::KEY_Escape);
        return DialogAction::Close;
    }
    let accept = out == FieldOutcome::Submitted
        || ui.button(
            "fp_ok",
            Rect::new(content.right() - 170.0, content.bottom() - 30.0, 80.0, 26.0),
            ok_label,
            true,
        );
    if ui.button(
        "fp_cancel",
        Rect::new(content.right() - 80.0, content.bottom() - 30.0, 80.0, 26.0),
        "Cancel",
        true,
    ) {
        return DialogAction::Close;
    }
    if accept {
        if *mode == FileMode::OpenFolder {
            // The folder being browsed is the choice.
            return DialogAction::FileChosen {
                path: picker.dir.clone(),
                mode: *mode,
                target: *target,
                close_after: *close_after,
            };
        }
        let chosen = if !name.trim().is_empty() {
            picker.resolve(name)
        } else {
            picker.selected.and_then(|i| {
                let e = picker.entries.get(i)?;
                (!e.is_dir).then(|| picker.dir.join(&e.name))
            })
        };
        if let Some(path) = chosen {
            action = DialogAction::FileChosen {
                path,
                mode: *mode,
                target: *target,
                close_after: *close_after,
            };
        }
    }
    action
}

/// Sublime-style Goto File palette: a top-centred query field over a
/// scrollable, clickable list of fuzzy matches.
fn draw_quick_open(ui: &mut Ui, dlg: &mut Dialog, win: Rect) -> DialogAction {
    use xkbcommon::xkb::keysyms::*;
    let Dialog::QuickOpen {
        query,
        files,
        matches,
        filtered_query,
        selected,
        scroll,
        root,
    } = dlg
    else {
        return DialogAction::None;
    };
    ui.block_press(win);
    ui.set_cursor(win, CursorKind::Default);
    ui.fill_rgba(win, (0.0, 0.0, 0.0, 0.18));
    let dw = (win.w - 24.0).max(80.0).min(660.0);
    let dh = (win.h - 16.0).max(80.0).min(360.0);
    let x = win.x + ((win.w - dw) / 2.0).max(0.0);
    let y = (win.y + 64.0).min((win.bottom() - dh).max(win.y));
    let panel = Rect::new(x, y, dw, dh);
    ui.panel_shadow(panel, 8.0);
    ui.fill_rrect(panel, 8.0, ui.st.palette.surface);
    ui.stroke_rrect(panel, 8.0, ui.st.palette.border, 1.0);
    // The full-window block above must not shield the palette's own
    // widgets from claiming a press.
    ui.st.claim_priority = true;

    let field = Rect::new(
        panel.x + 10.0,
        panel.y + 10.0,
        (panel.w - 20.0).max(20.0),
        28.0,
    );
    let list = Rect::new(
        panel.x + 6.0,
        panel.y + 46.0,
        (panel.w - 12.0).max(20.0),
        (panel.h - 46.0 - 26.0).max(16.0),
    );
    let row_h = 22.0;
    let rows = (list.h / row_h).floor().max(1.0) as usize;

    // Up/Down/Page keys steer the result list; text keys stay for the
    // focused field.
    let mut nav = 0i32;
    let mut page = 0i32;
    ui.st.keys.retain(|k| {
        if k.ctrl {
            return true;
        }
        match k.sym {
            KEY_Up => {
                nav -= 1;
                false
            }
            KEY_Down => {
                nav += 1;
                false
            }
            KEY_Page_Up => {
                page -= 1;
                false
            }
            KEY_Page_Down => {
                page += 1;
                false
            }
            _ => true,
        }
    });

    if ui.st.focus.is_none() {
        ui.st.focus = Some("quickopen_q".to_string());
    }
    let out = ui.text_field("quickopen_q", field, query, true);
    let mut fallback_escape = false;
    let mut fallback_submit = false;
    ui.st.keys.retain(|k| {
        if !k.ctrl && k.sym == KEY_Escape {
            fallback_escape = true;
            false
        } else if !k.ctrl && (k.sym == KEY_Return || k.sym == KEY_KP_Enter) {
            fallback_submit = true;
            false
        } else {
            true
        }
    });
    if out == FieldOutcome::Cancelled || fallback_escape {
        return DialogAction::Close;
    }

    if *query != *filtered_query {
        *matches = waypad_core::quickopen::filter_indices(files, query, 500);
        *filtered_query = query.clone();
        *selected = 0;
        *scroll = 0.0;
    }
    if page != 0 {
        nav += page.signum() * rows as i32;
    }
    if !matches.is_empty() {
        let max = (matches.len() - 1) as i32;
        *selected = ((*selected as i32) + nav).clamp(0, max) as usize;
    } else {
        *selected = 0;
    }
    let max_scroll = (matches.len().saturating_sub(rows)) as f64 * row_h;
    *scroll = scroll.clamp(0.0, max_scroll);
    // Keep the selected row inside the visible list.
    let sel_y = *selected as f64 * row_h;
    if sel_y < *scroll {
        *scroll = sel_y;
    }
    if sel_y + row_h > *scroll + list.h {
        *scroll = (sel_y + row_h - list.h).min(max_scroll);
    }
    if ui.hovered(list) && ui.st.wheel != 0 {
        *scroll = (*scroll + ui.st.wheel as f64 * row_h * 3.0).clamp(0.0, max_scroll);
        ui.st.wheel = 0;
    }

    ui.fill_rrect(list, 4.0, ui.st.palette.field_bg);
    ui.stroke_rrect(list, 4.0, ui.st.palette.border, 1.0);
    let mut chosen: Option<PathBuf> = None;
    if matches.is_empty() {
        let msg = if files.is_empty() {
            "No files found in this folder"
        } else {
            "No matching files"
        };
        ui.text(
            list.x + 10.0,
            ui.line_top(list, 13.0),
            msg,
            FontKind::Sans,
            13.0,
            ui.st.palette.text_dim,
        );
    } else {
        let first = (*scroll / row_h).floor() as usize;
        ui.ctx.save();
        ui.ctx.rectangle(list.x, list.y, list.w, list.h);
        let _ = ui.ctx.clip();
        for midx in first..(first + rows).min(matches.len()) {
            let f = &files[matches[midx]];
            let ry = list.y + midx as f64 * row_h - *scroll;
            let rr = Rect::new(list.x, ry, list.w, row_h);
            let is_sel = midx == *selected;
            if is_sel {
                ui.fill_rrect(rr, 3.0, ui.st.palette.sel_bg);
            } else if ui.hovered(rr) {
                ui.fill_rrect(rr, 3.0, ui.st.palette.button_hover);
            }
            let fg = if is_sel {
                ui.st.palette.on_accent
            } else {
                ui.st.palette.text
            };
            let detail_fg = if is_sel {
                ui.st.palette.on_accent
            } else {
                ui.st.palette.text_dim
            };
            let name_w = (list.w * 0.55).max(60.0);
            let name = elide(ui, &f.name, FontKind::SansBold, 13.0, name_w - 16.0);
            let nx = rr.x + 8.0;
            ui.text(
                nx,
                ui.line_top(rr, 13.0),
                &name,
                FontKind::SansBold,
                13.0,
                fg,
            );
            let detail = if f.display == f.name {
                String::new()
            } else {
                f.display
                    .strip_suffix(&f.name)
                    .unwrap_or(&f.display)
                    .trim_end_matches('/')
                    .to_string()
            };
            let dx = nx + ui.measure(&name, FontKind::SansBold, 13.0) + 12.0;
            let avail = rr.right() - dx - 8.0;
            if !detail.is_empty() && avail > 20.0 {
                let shown = elide(ui, &detail, FontKind::Sans, 12.0, avail);
                ui.text(
                    dx,
                    ui.line_top(rr, 12.0),
                    &shown,
                    FontKind::Sans,
                    12.0,
                    detail_fg,
                );
            }
            if ui.clickable(&format!("qo-row-{midx}"), rr) {
                chosen = Some(f.path.clone());
            }
        }
        let _ = ui.ctx.restore();
    }

    let submit = out == FieldOutcome::Submitted || fallback_submit;
    if chosen.is_none() && submit && !matches.is_empty() {
        if let Some(&fi) = matches.get(*selected) {
            chosen = Some(files[fi].path.clone());
        }
    }

    // Footer: count + workspace root on the left, key hints on the right.
    let footer = Rect::new(
        panel.x + 10.0,
        panel.bottom() - 24.0,
        (panel.w - 20.0).max(20.0),
        20.0,
    );
    let count = if matches.is_empty() {
        format!("{} files", files.len())
    } else if matches.len() >= 500 && files.len() > matches.len() {
        format!("500+ matches of {} files", files.len())
    } else {
        format!("{} of {} files", matches.len(), files.len())
    };
    let left = format!(
        "{} · {}",
        count,
        short_path(&root.display().to_string(), 48)
    );
    let hint = "↑↓ Navigate   Enter Open   Esc Cancel";
    let hint_w = ui.measure(hint, FontKind::Sans, 11.0);
    let left_w = (footer.w - hint_w - 12.0).max(20.0);
    let left = elide(ui, &left, FontKind::Sans, 11.0, left_w);
    ui.text(
        footer.x,
        ui.line_top(footer, 11.0),
        &left,
        FontKind::Sans,
        11.0,
        ui.st.palette.text_dim,
    );
    if hint_w + 8.0 < footer.w {
        ui.text(
            footer.right() - hint_w,
            ui.line_top(footer, 11.0),
            hint,
            FontKind::Sans,
            11.0,
            ui.st.palette.text_dim,
        );
    }

    if let Some(path) = chosen {
        return DialogAction::FileChosen {
            path,
            mode: FileMode::Open,
            target: None,
            close_after: false,
        };
    }
    if let Some((px, py)) = ui.st.press {
        if !panel.contains(px, py) {
            return DialogAction::Close;
        }
    }
    DialogAction::None
}

fn draw_dialog(ui: &mut Ui, dlg: &mut Dialog, w: f64, h: f64) -> DialogAction {
    let win = Rect::new(0.0, 0.0, w, h);
    // The file picker uses the toolkit's dialog frame (title row and
    // close button included) instead of the plain panel below.
    if let Dialog::FilePicker { .. } = dlg {
        return draw_file_picker(ui, dlg, win);
    }
    if let Dialog::QuickOpen { .. } = dlg {
        return draw_quick_open(ui, dlg, win);
    }
    ui.fill_rgba(win, (0.0, 0.0, 0.0, 0.28));
    ui.set_cursor(win, CursorKind::Default);
    let dw = 460.0f64.min(w - 40.0);
    let (dh, _title): (f64, String) = match dlg {
        Dialog::About => (170.0, "About Waypad".into()),
        Dialog::GoTo { .. } => (140.0, "Go to Line".into()),
        Dialog::QuickOpen { .. } => (0.0, String::new()),
        Dialog::Message { title, .. } => (170.0, title.clone()),
        Dialog::ConfirmClose { title, .. } => (160.0, format!("Save changes to \"{title}\"?")),
        Dialog::ConfirmDiscard { .. } => (160.0, "Discard unsaved changes?".into()),
        Dialog::ConfirmCloseWindow { .. } => (180.0, "Unsaved changes".into()),
        Dialog::ConfirmReload { title, .. } => (160.0, format!("Reload \"{title}\"?")),
        Dialog::MixedEndings { .. } => (170.0, "Mixed line endings detected".into()),
        // Handled above; never reached.
        Dialog::FilePicker { .. } => (460.0, String::new()),
    };
    let r = Rect::new((w - dw) / 2.0, (h - dh) / 2.0, dw, dh);
    ui.panel_shadow(r, 8.0);
    ui.fill_rrect(r, 8.0, ui.st.palette.surface);
    ui.stroke_rrect(r, 8.0, ui.st.palette.border, 1.0);
    let mut action = DialogAction::None;
    let mut close = false;
    match dlg {
        // Handled above by draw_file_picker / draw_quick_open.
        Dialog::FilePicker { .. } => {}
        Dialog::QuickOpen { .. } => {}
        Dialog::About => {
            ui.text(
                r.x + 20.0,
                r.y + 18.0,
                "Waypad",
                FontKind::SansBold,
                18.0,
                ui.st.palette.text,
            );
            ui.text(
                r.x + 20.0,
                r.y + 48.0,
                "A fast and small text editor for Wayland.",
                FontKind::Sans,
                13.0,
                ui.st.palette.text,
            );
            ui.text(
                r.x + 20.0,
                r.y + 68.0,
                "Raw Wayland, persistent buffers,",
                FontKind::Sans,
                13.0,
                ui.st.palette.text_dim,
            );
            ui.text(
                r.x + 20.0,
                r.y + 88.0,
                "tabbed documents and multiple panes.",
                FontKind::Sans,
                13.0,
                ui.st.palette.text_dim,
            );
            ui.text(
                r.x + 20.0,
                r.y + 112.0,
                &format!("Version {}", env!("CARGO_PKG_VERSION")),
                FontKind::Sans,
                12.0,
                ui.st.palette.text_dim,
            );
            if ui.button(
                "dlg_ok",
                Rect::new(r.right() - 100.0, r.bottom() - 42.0, 80.0, 26.0),
                "OK",
                true,
            ) {
                close = true;
            }
        }
        Dialog::GoTo { text } => {
            ui.text(
                r.x + 20.0,
                r.y + 16.0,
                "Line number:",
                FontKind::Sans,
                13.0,
                ui.st.palette.text,
            );
            let fr = Rect::new(r.x + 20.0, r.y + 42.0, dw - 40.0, 26.0);
            if ui.st.focus.is_none() {
                ui.st.focus = Some("goto_field".to_string());
            }
            let out = ui.text_field("goto_field", fr, text, true);
            if out == FieldOutcome::Cancelled {
                close = true;
            }
            let submit = out == FieldOutcome::Submitted
                || ui.button(
                    "dlg_ok",
                    Rect::new(r.right() - 190.0, r.bottom() - 42.0, 80.0, 26.0),
                    "OK",
                    true,
                );
            if ui.button(
                "dlg_cancel",
                Rect::new(r.right() - 100.0, r.bottom() - 42.0, 80.0, 26.0),
                "Cancel",
                true,
            ) {
                close = true;
            }
            if submit {
                action = DialogAction::GoTo(text.clone());
            }
        }
        Dialog::Message { text, .. } => {
            let mut y = r.y + 20.0;
            for line in wrap_text(ui, text, FontKind::Sans, 13.0, dw - 40.0) {
                ui.text(
                    r.x + 20.0,
                    y,
                    &line,
                    FontKind::Sans,
                    13.0,
                    ui.st.palette.text,
                );
                y += 20.0;
            }
            if ui.button(
                "dlg_ok",
                Rect::new(r.right() - 100.0, r.bottom() - 42.0, 80.0, 26.0),
                "OK",
                true,
            ) {
                close = true;
            }
        }
        Dialog::ConfirmClose { pane, tab, .. } => {
            ui.text(
                r.x + 20.0,
                r.y + 18.0,
                "Your changes will be lost if you don't save them.",
                FontKind::Sans,
                13.0,
                ui.st.palette.text_dim,
            );
            if ui.button(
                "dlg_save",
                Rect::new(r.right() - 280.0, r.bottom() - 42.0, 80.0, 26.0),
                "Save",
                true,
            ) {
                action = DialogAction::SaveClose(*pane, *tab);
            }
            if ui.button(
                "dlg_discard",
                Rect::new(r.right() - 190.0, r.bottom() - 42.0, 90.0, 26.0),
                "Don't Save",
                true,
            ) {
                action = DialogAction::DiscardClose(*pane, *tab);
            }
            if ui.button(
                "dlg_cancel",
                Rect::new(r.right() - 100.0, r.bottom() - 42.0, 80.0, 26.0),
                "Cancel",
                true,
            ) {
                close = true;
            }
        }
        Dialog::MixedEndings {
            pane,
            tab,
            info,
            target,
        } => {
            let mut y = r.y + 18.0;
            for line in wrap_text(
                ui,
                &format!(
                    "This file mixes line endings: {} Windows (CRLF), {} Unix (LF), {} Macintosh (CR).",
                    info.crlf, info.lf, info.cr
                ),
                FontKind::Sans,
                13.0,
                dw - 40.0,
            ) {
                ui.text(r.x + 20.0, y, &line, FontKind::Sans, 13.0, ui.st.palette.text_dim);
                y += 20.0;
            }
            if ui.button(
                "dlg_convert",
                Rect::new(r.right() - 300.0, r.bottom() - 42.0, 160.0, 26.0),
                &format!("Convert to {}", target.label()),
                true,
            ) {
                action = DialogAction::ConvertEndings(*pane, *tab, *target);
            }
            if ui.button(
                "dlg_keep",
                Rect::new(r.right() - 130.0, r.bottom() - 42.0, 110.0, 26.0),
                "Keep as is",
                true,
            ) {
                close = true;
            }
        }
        Dialog::ConfirmReload { pane, tab, .. } => {
            ui.text(
                r.x + 20.0,
                r.y + 18.0,
                "Unsaved changes will be lost.",
                FontKind::Sans,
                13.0,
                ui.st.palette.text_dim,
            );
            if ui.button(
                "dlg_reload",
                Rect::new(r.right() - 190.0, r.bottom() - 42.0, 80.0, 26.0),
                "Reload",
                true,
            ) {
                action = DialogAction::Reload(*pane, *tab);
            }
            if ui.button(
                "dlg_cancel",
                Rect::new(r.right() - 100.0, r.bottom() - 42.0, 80.0, 26.0),
                "Cancel",
                true,
            ) {
                close = true;
            }
        }
        Dialog::ConfirmCloseWindow { count } => {
            ui.text(
                r.x + 20.0,
                r.y + 18.0,
                &format!("{count} tab(s) have unsaved changes."),
                FontKind::Sans,
                13.0,
                ui.st.palette.text,
            );
            ui.text(
                r.x + 20.0,
                r.y + 40.0,
                "Closing this window will discard them \u{2014}",
                FontKind::Sans,
                13.0,
                ui.st.palette.text_dim,
            );
            ui.text(
                r.x + 20.0,
                r.y + 60.0,
                "they won't be restored on the next launch.",
                FontKind::Sans,
                13.0,
                ui.st.palette.text_dim,
            );
            if ui.button(
                "dlg_save_close_window",
                Rect::new(r.right() - 390.0, r.bottom() - 42.0, 140.0, 26.0),
                "Save & Close",
                true,
            ) {
                action = DialogAction::SaveCloseWindow;
            }
            if ui.button(
                "dlg_discard_close_window",
                Rect::new(r.right() - 240.0, r.bottom() - 42.0, 140.0, 26.0),
                "Discard & Close",
                true,
            ) {
                action = DialogAction::DiscardCloseWindow;
            }
            if ui.button(
                "dlg_cancel",
                Rect::new(r.right() - 100.0, r.bottom() - 42.0, 80.0, 26.0),
                "Cancel",
                true,
            ) {
                close = true;
            }
        }
        Dialog::ConfirmDiscard { count, keep } => {
            ui.text(
                r.x + 20.0,
                r.y + 18.0,
                &format!("{count} modified tab(s) will be closed without saving."),
                FontKind::Sans,
                13.0,
                ui.st.palette.text_dim,
            );
            if ui.button(
                "dlg_discard_all",
                Rect::new(r.right() - 300.0, r.bottom() - 42.0, 170.0, 26.0),
                "Discard and Close",
                true,
            ) {
                action = DialogAction::DiscardBulk(*keep);
            }
            if ui.button(
                "dlg_cancel",
                Rect::new(r.right() - 100.0, r.bottom() - 42.0, 80.0, 26.0),
                "Cancel",
                true,
            ) {
                close = true;
            }
        }
    }
    // Keyboard: Esc cancels, Enter confirms (fields consume first).
    let keys: Vec<u32> = ui.st.keys.drain(..).map(|k| k.sym).collect();
    for sym in keys {
        use xkbcommon::xkb::keysyms::*;
        if sym == KEY_Escape {
            close = true;
        } else if sym == KEY_Return || sym == KEY_KP_Enter {
            match dlg {
                Dialog::GoTo { text } => action = DialogAction::GoTo(text.clone()),
                Dialog::ConfirmClose { pane, tab, .. } => {
                    action = DialogAction::SaveClose(*pane, *tab)
                }
                // Enter is handled by the focused field / buttons.
                Dialog::FilePicker { .. } => {}
                _ => close = true,
            }
        }
    }
    if matches!(action, DialogAction::None) && close {
        return DialogAction::Close;
    }
    action
}

fn wrap_text(ui: &Ui, text: &str, kind: FontKind, size: f64, max_w: f64) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for word in para.split_whitespace() {
            let cand = if line.is_empty() {
                word.to_string()
            } else {
                format!("{line} {word}")
            };
            if ui.measure(&cand, kind, size) > max_w && !line.is_empty() {
                out.push(line);
                line = word.to_string();
            } else {
                line = cand;
            }
        }
        out.push(line);
    }
    out
}

fn elide(ui: &Ui, text: &str, kind: FontKind, size: f64, max_w: f64) -> String {
    if ui.measure(text, kind, size) <= max_w {
        return text.to_string();
    }
    let ell = "…";
    let ew = ui.measure(ell, kind, size);
    let mut out = String::new();
    for c in text.chars() {
        let cand = format!("{out}{c}");
        if ui.measure(&cand, kind, size) + ew > max_w {
            break;
        }
        out = cand;
    }
    out.push_str(ell);
    out
}

// Keep unused-import warnings honest: char_len used in find/status.
#[allow(dead_code)]
fn _uses(_: &Path) {
    let _ = char_len("");
}

/// Local file paths from a `text/uri-list` payload (percent-decoded,
/// non-files and non-file URIs dropped).
pub(crate) fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim().trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix("file://") else {
            continue;
        };
        // file://host/path -- keep the path part for local hosts.
        let path_part = if let Some(idx) = rest.find('/') {
            &rest[idx..]
        } else {
            continue;
        };
        let bytes = path_part.as_bytes();
        let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let Ok(v) =
                    u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
                {
                    decoded.push(v);
                    i += 3;
                    continue;
                }
            }
            decoded.push(bytes[i]);
            i += 1;
        }
        let p = PathBuf::from(String::from_utf8_lossy(&decoded).into_owned());
        if p.is_file() {
            out.push(p);
        }
    }
    out
}

/// Shorten a path for a menu label, keeping its tail.
fn short_path(p: &str, max: usize) -> String {
    let chars: Vec<char> = p.chars().collect();
    if chars.len() <= max {
        return p.to_string();
    }
    let tail: String = chars[chars.len() - (max - 1)..].iter().collect();
    format!("…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!(
            "waypad-gui-{tag}-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        Store::new(waypad_core::Paths::at(&dir)).unwrap()
    }

    #[test]
    fn draw_empty_app_offscreen() {
        let store = temp_store("draw");
        let mut app = App::new(store, false, true, &[]);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 1100, 760).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 1100.0, 760.0);
        }
        let distinct = {
            let data = surf.data().unwrap();
            data.chunks_exact(4)
                .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect::<std::collections::HashSet<u32>>()
        };
        assert!(
            distinct.len() > 3,
            "expected a painted UI, got {} colours",
            distinct.len()
        );
        let path = std::env::temp_dir().join("waypad-draw-empty.png");
        let mut f = std::fs::File::create(&path).unwrap();
        surf.write_to_png(&mut f).unwrap();
    }

    #[test]
    fn save_as_dialog_with_multibyte_name_does_not_panic() {
        // The Save-As name field is focused with a cursor placed by
        // byte length; a name like "aé" used to focus it with the char
        // count, landing inside the 'é' and panicking on the first draw.
        let dir = std::env::temp_dir().join(format!(
            "waypad-mbname-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("aé");
        std::fs::write(&path, "x").unwrap();
        let store = temp_store("mbname");
        let mut app = App::new(store, false, true, &[]);
        app.open_path(&path);
        app.exec_action(Action::SaveAs);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        // The field cursor is a valid char boundary of the name.
        let name = app
            .dialog
            .as_ref()
            .and_then(|d| match d {
                Dialog::FilePicker { name, .. } => Some(name.clone()),
                _ => None,
            })
            .expect("Save-As opened the file picker");
        assert_eq!(name, "aé");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escape_closes_the_file_picker() {
        let store = temp_store("escpicker");
        let mut app = App::new(store, false, true, &[]);
        let esc = || crate::ui::KeyEv {
            sym: xkbcommon::xkb::keysyms::KEY_Escape,
            ctrl: false,
            shift: false,
            utf8: String::new(),
        };
        let draw = |app: &mut App| {
            let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        };
        // Save As: the focused name field reports the Escape.
        app.exec_action(Action::SaveAs);
        assert!(matches!(app.dialog, Some(Dialog::FilePicker { .. })));
        app.ui.push_key(esc());
        draw(&mut app);
        assert!(app.dialog.is_none(), "Escape closed Save As");
        // Open Folder: no field is focused, the picker drains it.
        app.exec_action(Action::OpenFolder);
        assert!(matches!(app.dialog, Some(Dialog::FilePicker { .. })));
        app.ui.push_key(esc());
        draw(&mut app);
        assert!(app.dialog.is_none(), "Escape closed Open Folder");
    }

    #[test]
    fn draw_rich_scene_offscreen() {
        let store = temp_store("rich");
        let mut app = App::new(store, false, true, &[]);
        {
            let doc = app.active_doc_mut().unwrap();
            doc.insert("fn main() {\n    println!(\"hello, waypad\");\n}\n");
            doc.set_caret(Pos::new(1, 4), false);
            doc.move_caret(waypad_core::Movement::End, true, 10);
        }
        app.split_pane(SplitDir::Row);
        app.active_doc_mut()
            .unwrap()
            .insert("// second pane\nlet x = 42;\n");
        app.find.open = true;
        app.find.replace = true;
        app.find.query = "waypad".into();
        app.settings.dark_theme = true;
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 1100, 760).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 1100.0, 760.0);
        }
        let path = std::env::temp_dir().join("waypad-draw-rich.png");
        let mut f = std::fs::File::create(&path).unwrap();
        surf.write_to_png(&mut f).unwrap();
    }

    /// Not a correctness test: prints timings of the hot paths on a
    /// 200k-line document. Run with
    /// `cargo test --release -p waypad -- --ignored --nocapture perf_probe`.
    #[test]
    #[ignore]
    fn perf_probe() {
        let store = temp_store("perf");
        let mut app = App::new(store, false, true, &[]);
        let text = "fn main() { let x = 42; // some comment text here }\n".repeat(200_000);
        app.active_doc_mut().unwrap().insert(&text);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 1100, 760).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        // Warm-up (cold caches are one-time costs).
        app.draw_frame(&ctx, 1100.0, 760.0);
        for i in 0..2 {
            let t = std::time::Instant::now();
            app.draw_frame(&ctx, 1100.0, 760.0);
            eprintln!("perf: plain draw {i}: {:?}", t.elapsed());
        }
        app.active_doc_mut().unwrap().anchor = Some(Pos::new(0, 0));
        let end = app.active_doc().unwrap().buffer.doc_end();
        app.active_doc_mut().unwrap().caret = end;
        let t = std::time::Instant::now();
        app.draw_frame(&ctx, 1100.0, 760.0);
        eprintln!("perf: big selection draw: {:?}", t.elapsed());
        app.active_doc_mut().unwrap().anchor = None;
        app.active_doc_mut()
            .unwrap()
            .set_caret(Pos::new(0, 3), false);
        // Find bar open with a query hitting every line.
        app.find.open = true;
        app.find.query = "main".into();
        let t = std::time::Instant::now();
        app.draw_frame(&ctx, 1100.0, 760.0);
        eprintln!(
            "perf: find matches draw ({} matches): {:?}",
            app.find_matches.len(),
            t.elapsed()
        );
        let t = std::time::Instant::now();
        app.draw_frame(&ctx, 1100.0, 760.0);
        eprintln!("perf: find matches draw again: {:?}", t.elapsed());
        // Unmatched bracket scan: caret right after '(' with no ')'.
        app.find.open = false;
        app.active_doc_mut()
            .unwrap()
            .insert(&format!("({}", "x".repeat(60_000)));
        let pos = Pos::new(200_001, 0);
        app.active_doc_mut().unwrap().set_caret(pos, false);
        let t = std::time::Instant::now();
        app.draw_frame(&ctx, 1100.0, 760.0);
        eprintln!("perf: unmatched bracket draw: {:?}", t.elapsed());
        // Typing cost in the middle of a big document (newline rebuilds).
        let mid = Pos::new(100_000, 10);
        app.active_doc_mut().unwrap().set_caret(mid, false);
        let t = std::time::Instant::now();
        for _ in 0..50 {
            app.active_doc_mut().unwrap().insert("\n");
        }
        eprintln!("perf: 50 newline inserts: {:?}", t.elapsed());
        let t = std::time::Instant::now();
        for _ in 0..50 {
            app.active_doc_mut().unwrap().insert("x");
        }
        eprintln!("perf: 50 plain inserts: {:?}", t.elapsed());
    }

    #[test]
    #[ignore]
    fn icon_preview() {
        // Renders every toolbar icon at real size in a row, for visual
        // inspection (upscale the PNG afterwards).
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 19 * 30, 30).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        let mut st = crate::ui::UiState::new();
        st.palette = crate::ui::PALETTE_DARK;
        let ui = crate::ui::Ui::new(&ctx, &mut st);
        ui.fill(
            crate::ui::Rect::new(0.0, 0.0, 19.0 * 30.0, 30.0),
            ui.st.palette.window,
        );
        let icons = [
            ToolIcon::New,
            ToolIcon::Open,
            ToolIcon::Save,
            ToolIcon::SaveAs,
            ToolIcon::Close,
            ToolIcon::Cut,
            ToolIcon::Copy,
            ToolIcon::Paste,
            ToolIcon::Undo,
            ToolIcon::Redo,
            ToolIcon::Find,
            ToolIcon::Replace,
            ToolIcon::ZoomIn,
            ToolIcon::ZoomOut,
            ToolIcon::Wrap,
            ToolIcon::SplitH,
            ToolIcon::SplitV,
        ];
        for (i, icon) in icons.iter().enumerate() {
            let r = crate::ui::Rect::new(4.0 + i as f64 * 30.0, 4.0, 24.0, 22.0);
            draw_tool_icon(&ui, *icon, r, ui.st.palette.text);
        }
        let mut f = std::fs::File::create("/tmp/icons.png").unwrap();
        surf.write_to_png(&mut f).unwrap();
    }

    #[test]
    #[ignore]
    fn caret_preview() {
        let store = temp_store("caret");
        let mut app = App::new(store, false, true, &[]);
        {
            let doc = app.active_doc_mut().unwrap();
            doc.insert("iiiiiiii\nMMMMMMMM\nWWWWWWWW\n");
            doc.set_caret(Pos::new(1, 4), false);
        }
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 520, 300).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 520.0, 300.0);
        }
        let mut f = std::fs::File::create("/tmp/waypad-caret.png").unwrap();
        surf.write_to_png(&mut f).unwrap();
    }

    #[test]
    #[ignore]
    fn wrap_preview() {
        let store = temp_store("wrapmd");
        let mut app = App::new(store, false, true, &[]);
        app.settings.word_wrap = true;
        {
            let doc = app.active_doc_mut().unwrap();
            doc.insert("## Controls\n\n- First item with a fairly long description that must wrap around the view width.\n- Second item, also long enough to wrap because the window is narrow.\n- Third one.\n");
            doc.path = Some(std::path::PathBuf::from("/tmp/controls.md"));
            doc.anchor = Some(Pos::new(2, 0));
            doc.caret = Pos::new(4, 12);
        }
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 520, 300).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 520.0, 300.0);
        }
        let mut f = std::fs::File::create("/tmp/waypad-wrap.png").unwrap();
        surf.write_to_png(&mut f).unwrap();
    }

    #[test]
    fn screenshot_scene() {
        let store = temp_store("shot");
        let mut app = App::new(store, false, true, &[]);
        {
            let doc = app.active_doc_mut().unwrap();
            let mut src = String::from("// Waypad - a fast and small text editor for Wayland\n");
            src.push_str(
                "// This is a deliberately long comment line that must wrap across several visual rows when word wrap is enabled, demonstrating the wrapped view mode without a horizontal scrollbar.\n",
            );
            src.push_str("fn main() {\n");
            for i in 0..70 {
                src.push_str(&format!(
                    "    let value_{i} = compute({i}); // waypad helper {i}\n"
                ));
            }
            src.push_str("}\n");
            doc.insert(&src);
            doc.set_caret(Pos::new(8, 4), false);
            doc.move_caret(waypad_core::Movement::End, true, 10);
            // Give it a file name so syntax detection picks Rust.
            doc.path = Some(std::path::PathBuf::from("/tmp/waypad-demo.rs"));
        }
        app.split_pane(SplitDir::Row);
        app.active_doc_mut()
            .unwrap()
            .insert("// second pane\nlet x = 42;\nlet y = x * 2;\n");
        app.find.open = true;
        app.find.replace = true;
        app.find.query = "waypad".into();
        app.find.replacement = "WAYPAD".into();
        app.settings.dark_theme = true;
        app.settings.word_wrap = true;
        // Highlight the pane that contains the matches.
        app.active_pane = 0;
        // Edit menu open with the keyboard highlight on Toggle Comment.
        app.ui.open_menu = Some("Edit".into());
        app.ui.menu_sel = Some(16);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 1100, 760).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 1100.0, 760.0);
        }
        let path = std::env::temp_dir().join("waypad-screenshot.png");
        let mut f = std::fs::File::create(&path).unwrap();
        surf.write_to_png(&mut f).unwrap();
        // The find highlights must be in the cache after the draw.
        assert!(!app.find_matches.is_empty(), "expected find highlights");
    }

    /// The "Replace:" label is wider than the old fixed field
    /// column, so the replace field overdrew its last characters.
    /// The field must start after the measured label width.
    #[test]
    fn replace_label_not_clipped_by_field() {
        let store = temp_store("findrepllabel");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("alpha beta\n");
        app.find.open = true;
        app.find.replace = true;
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        // The replace field is the lowest registered text rect.
        let field = app
            .ui
            .text_rects
            .iter()
            .max_by(|a, b| a.y.partial_cmp(&b.y).unwrap())
            .expect("replace field registered")
            .clone();
        let label_w = {
            let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 64, 64).unwrap();
            let ctx = cairo::Context::new(&surf).unwrap();
            let mut st = crate::ui::UiState::new();
            let ui = Ui::new(&ctx, &mut st);
            ui.measure("Replace:", FontKind::Sans, 13.0)
        };
        assert!(
            field.x >= 8.0 + label_w + 4.0,
            "replace field at {} clips label ({}px wide)",
            field.x,
            label_w
        );
    }

    /// Find-bar checkboxes are sized from their measured labels:
    /// with fixed widths, "Match case"/"Whole word" overflowed into
    /// the next checkbox (boxes touching the preceding label).
    /// Pixel check: each box's left edge must clear the previous
    /// label's measured width plus a gap.
    #[test]
    fn editor_text_area_registers_ibeam_cursor() {
        let store = temp_store("editorcursor");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut()
            .unwrap()
            .insert("hello world\nsecond line\n");
        let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        let er = app.panes[0].editor_rect;
        let top_at = |x: f64, y: f64| {
            app.ui
                .cursor_rects
                .iter()
                .rev()
                .find(|(r, _)| r.contains(x, y))
                .map(|(_, k)| *k)
        };
        // Text columns show the I-beam cursor, not the arrow.
        assert_eq!(
            top_at(er.x + 120.0, er.y + 30.0),
            Some(crate::ui::CursorKind::Text),
            "editor text area must use the I-beam cursor"
        );
        // The line-number/bookmark gutter stays non-text (arrow).
        assert_ne!(
            top_at(er.x + 4.0, er.y + 30.0),
            Some(crate::ui::CursorKind::Text),
            "gutter keeps the default arrow"
        );
    }

    #[test]
    fn find_bar_controls_do_not_overlap() {
        let store = temp_store("findbar");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("alpha beta\n");
        app.find.open = true;
        // Label widths as the draw code measures them.
        let widths = {
            let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 64, 64).unwrap();
            let ctx = cairo::Context::new(&surf).unwrap();
            let mut st = crate::ui::UiState::new();
            let ui = Ui::new(&ctx, &mut st);
            ["Match case", "Whole word"]
                .iter()
                .map(|l| ui.measure(l, FontKind::Sans, 13.0))
                .collect::<Vec<_>>()
        };
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        surf.flush();
        // Checkbox squares sit in the find-bar row just below the
        // editor: rows top+10..top+26 (16px box in a 24px row at +6).
        let top = app.panes[0].editor_rect.bottom() as i32;
        let (y0, y1) = (top + 10, top + 26);
        let data = surf.data().unwrap();
        let bs = crate::ui::PALETTE_LIGHT.border_strong;
        let (br, bg, bb) = (
            (bs.0 * 255.0) as i32,
            (bs.1 * 255.0) as i32,
            (bs.2 * 255.0) as i32,
        );
        let is_border = |x: i32, y: i32| {
            let i = ((y * 900 + x) * 4) as usize;
            (data[i + 2] as i32 - br).abs() < 25
                && (data[i + 1] as i32 - bg).abs() < 25
                && (data[i] as i32 - bb).abs() < 25
        };
        // Columns whose vertical border run matches a box edge
        // (rounded corners leave ~10 full-color rows). Cluster
        // consecutive columns; a new cluster >=20px after the last
        // box start is the next box (its right edge clusters too).
        let mut boxes: Vec<i32> = Vec::new();
        let mut prev = false;
        for x in 260..750 {
            let count = (y0..y1).filter(|&y| is_border(x, y)).count();
            let hit = count >= 9;
            if hit && !prev && boxes.last().map_or(true, |&b| x - b >= 20) {
                boxes.push(x);
            }
            prev = hit;
        }
        assert!(boxes.len() >= 3, "checkbox edges not found: {boxes:?}");
        for i in 0..2 {
            let needed = boxes[i] + 19 + widths[i] as i32 + 6;
            assert!(
                boxes[i + 1] >= needed,
                "label {} ({:.0}px) crowds next box: box {} at {}, need >= {}",
                ["Match case", "Whole word"][i],
                widths[i],
                i + 1,
                boxes[i + 1],
                needed
            );
        }
    }

    /// The caret overlay is painted after the whole frame, so it
    /// must not draw carets that an open dropdown menu covers (the
    /// in-frame caret is correctly hidden under the menu; the
    /// overlay used to blink through it).
    #[test]
    fn caret_overlay_hidden_under_open_menu() {
        let store = temp_store("caretooverlaymenu");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("alpha\nbeta\ngamma\n");
        app.active_doc_mut()
            .unwrap()
            .set_caret(Pos::new(0, 0), false);
        let (w, h) = (520.0, 300.0);
        let warm = cairo::ImageSurface::create(cairo::Format::ARgb32, w as i32, h as i32).unwrap();
        {
            let ctx = cairo::Context::new(&warm).unwrap();
            app.draw_frame(&ctx, w, h);
        }
        // Overlay alone on a blank surface: caret pixel present.
        let caret_alpha = |app: &App| -> u8 {
            let r = app.ui.caret_rects[0];
            let mut surf =
                cairo::ImageSurface::create(cairo::Format::ARgb32, w as i32, h as i32).unwrap();
            {
                let ctx = cairo::Context::new(&surf).unwrap();
                app.paint_caret_overlay(&ctx);
            }
            surf.flush();
            let data = surf.data().unwrap();
            let idx = ((r.y as i32 + 2) * w as i32 + r.x as i32) as usize * 4;
            data[idx + 3]
        };
        app.blink_visible = false;
        {
            let ctx = cairo::Context::new(&warm).unwrap();
            app.draw_frame(&ctx, w, h);
        }
        assert_ne!(caret_alpha(&app), 0, "overlay paints the caret");
        // With the File menu open, its dropdown covers the caret on
        // line 0: the overlay must skip it.
        app.ui.open_menu = Some("File".into());
        app.blink_visible = false;
        {
            let ctx = cairo::Context::new(&warm).unwrap();
            app.draw_frame(&ctx, w, h);
        }
        assert_eq!(
            caret_alpha(&app),
            0,
            "overlay must not paint over the open menu"
        );
    }

    /// The caret overlay (used when a blink patches only the caret
    /// band) must be pixel-identical to the editor drawing the caret
    /// itself.
    #[test]
    fn caret_overlay_matches_editor_caret() {
        let store = temp_store("caretoverlay");
        let mut app = App::new(store, false, true, &[]);
        {
            let doc = app.active_doc_mut().unwrap();
            doc.insert("fn main() {\n    let value = 42;\n    println!(\"{value}\");\n}\n");
            doc.anchor = Some(Pos::new(1, 4));
            doc.caret = Pos::new(2, 9);
        }
        let (w, h) = (520.0, 300.0);
        // Warm up: the very first frame settles scroll/title state.
        {
            let warm =
                cairo::ImageSurface::create(cairo::Format::ARgb32, w as i32, h as i32).unwrap();
            let ctx = cairo::Context::new(&warm).unwrap();
            app.draw_frame(&ctx, w, h);
        }
        let mut shown =
            cairo::ImageSurface::create(cairo::Format::ARgb32, w as i32, h as i32).unwrap();
        app.blink_visible = true;
        {
            let ctx = cairo::Context::new(&shown).unwrap();
            app.draw_frame(&ctx, w, h);
        }
        let mut overlay =
            cairo::ImageSurface::create(cairo::Format::ARgb32, w as i32, h as i32).unwrap();
        app.blink_visible = false;
        {
            let ctx = cairo::Context::new(&overlay).unwrap();
            app.draw_frame(&ctx, w, h);
            app.paint_caret_overlay(&ctx);
        }
        shown.flush();
        overlay.flush();
        let a: Vec<u8> = shown.data().unwrap().to_vec();
        let b: Vec<u8> = overlay.data().unwrap().to_vec();
        assert!(a == b, "overlay differs from the editor's caret");
    }

    #[test]
    fn screenshot_multicursor() {
        let store = temp_store("mcshot");
        let mut app = App::new(store, false, true, &[]);
        {
            let doc = app.active_doc_mut().unwrap();
            doc.insert("let alpha = 1;\nlet beta = 2;\nlet gamma = 3;\nlet delta = 4;\n");
            doc.set_caret(Pos::new(0, 5), false);
            doc.anchor = Some(Pos::new(0, 4));
            for line in 1..3 {
                doc.add_cursor(Pos::new(line, 5), Some(Pos::new(line, 4)));
            }
            doc.path = Some(std::path::PathBuf::from("/tmp/multi.rs"));
        }
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 360).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 360.0);
        }
        let path = std::env::temp_dir().join("waypad-multicursor.png");
        let mut f = std::fs::File::create(&path).unwrap();
        surf.write_to_png(&mut f).unwrap();
        assert_eq!(app.active_doc().unwrap().cursor_count(), 3);
    }

    #[test]
    fn draw_csd_titlebar_offscreen() {
        let store = temp_store("csd");
        let mut app = App::new(store, false, true, &[]);
        app.csd_active = true;
        app.last_title = "demo.txt - Waypad".into();
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 700, 420).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 700.0, 420.0);
        }
        let path = std::env::temp_dir().join("waypad-csd.png");
        let mut f = std::fs::File::create(&path).unwrap();
        surf.write_to_png(&mut f).unwrap();
    }

    #[test]
    fn csd_titlebar_press_claims_move_and_close_quits() {
        let store = temp_store("csdclick");
        let mut app = App::new(store, false, true, &[]);
        app.csd_active = true;
        app.last_title = "demo.txt - Waypad".into();
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 700, 420).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 700.0, 420.0);
        // A press on the title area is claimed (window move) here.
        app.ui.on_press(350.0, 16.0);
        app.draw_frame(&ctx, 700.0, 420.0);
        assert!(app.ui.press_claimed, "title press claims the move gesture");
        // Double-click on the title consumes the double flag
        // (toggle-maximize branch; no toplevel in tests).
        app.toplevel_maximized = true;
        app.press_double = true;
        app.ui.on_press(350.0, 16.0);
        app.draw_frame(&ctx, 700.0, 420.0);
        assert!(!app.press_double, "double-click title toggles maximize");
        // Close button: press arms, release quits a clean app.
        // Button rect at w=700: x 664..700, centre (682, 16).
        app.ui.on_press(682.0, 16.0);
        app.draw_frame(&ctx, 700.0, 420.0);
        assert!(app.running, "press alone does not close");
        app.ui.on_release(682.0, 16.0);
        app.draw_frame(&ctx, 700.0, 420.0);
        assert!(!app.running, "close button quits");
    }

    #[test]
    fn session_id_restored_and_snapshotted() {
        let store = temp_store("sessionid");
        let mut session = Session::default();
        session.window.session_id = Some("sid-1".into());
        store.save_session(&session).unwrap();
        let mut app = App::new(store, true, true, &[]);
        assert_eq!(app.session_id.as_deref(), Some("sid-1"));
        // A compositor-created id replaces it and the snapshot
        // persists the new one for the next launch.
        app.session_id = Some("sid-2".into());
        let snap = app.session_snapshot();
        assert_eq!(snap.window.session_id.as_deref(), Some("sid-2"));
    }

    #[test]
    fn restore_dirty_buffer_from_backup() {
        let store = temp_store("restore");
        let mut session = Session::default();
        let tab = TabSession {
            id: "b1".into(),
            title: "Untitled-1".into(),
            dirty: true,
            backup: Some("b1.bak".into()),
            caret: (1, 2),
            ..TabSession::default()
        };
        session.panes[0].tabs.push(tab);
        store.save_session(&session).unwrap();
        store.write_backup("b1", "hello\nworld").unwrap();
        let app = App::new(store, true, true, &[]);
        let doc = app.active_doc().unwrap();
        assert_eq!(doc.text(), "hello\nworld");
        assert_eq!(doc.caret, Pos::new(1, 2));
        assert!(doc.dirty);
    }

    #[test]
    fn shutdown_roundtrip_keeps_dirty_buffers() {
        let store = temp_store("roundtrip");
        let mut app = App::new(store.clone(), false, true, &[]);
        app.active_doc_mut().unwrap().insert("persist me");
        app.active_doc_mut()
            .unwrap()
            .set_caret(Pos::new(0, 3), false);
        app.shutdown();
        drop(app); // release the session lock like process exit
        let app2 = App::new(store, true, true, &[]);
        let doc = app2.active_doc().unwrap();
        assert_eq!(doc.text(), "persist me");
        assert_eq!(doc.caret, Pos::new(0, 3));
    }

    #[test]
    fn uri_list_parsing() {
        let dir = std::env::temp_dir().join(format!("waypad-dnd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("a b.txt");
        let f2 = dir.join("x.txt");
        std::fs::write(&f1, "1").unwrap();
        std::fs::write(&f2, "2").unwrap();
        let enc = |p: &Path| p.to_string_lossy().replace(' ', "%20");
        let text = format!(
            "# comment\r\nfile://{}\r\nfile://localhost{}\r\nhttp://example.com/x\r\n",
            enc(&f1),
            enc(&f2)
        );
        let got = parse_uri_list(&text);
        assert_eq!(got, vec![f1, f2]);
        assert!(parse_uri_list("nonsense").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn menu_keyboard_navigation() {
        use xkbcommon::xkb::keysyms::*;
        let store = temp_store("menukey");
        let mut app = App::new(store, false, true, &[]);
        // Alt+F maps to File (the real key path needs a Wayland queue).
        assert_eq!(App::alt_menu_title(KEY_f), Some("File"));
        assert_eq!(App::alt_menu_title(KEY_n), Some("Encoding"));
        assert_eq!(App::alt_menu_title(KEY_1), None);
        app.ui.open_menu = Some("File".into());
        // Down selects the first item, Down again the next one.
        app.menu_key(KEY_Down);
        let first = app.ui.menu_sel;
        assert_eq!(first, Some(0));
        app.menu_key(KEY_Down);
        assert_ne!(app.ui.menu_sel, first);
        // Right switches to the next menu, resetting the highlight.
        app.menu_key(KEY_Right);
        assert_eq!(app.ui.open_menu.as_deref(), Some("Edit"));
        assert_eq!(app.ui.menu_sel, None);
        // Escape closes.
        app.menu_key(KEY_Escape);
        assert_eq!(app.ui.open_menu, None);
        assert_eq!(app.ui.menu_sel, None);
    }

    #[test]
    fn menu_item_click_closes_dropdown() {
        let store = temp_store("menuclick");
        let mut app = App::new(store, false, true, &[]);
        app.ui.open_menu = Some("File".into());
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 400).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 800.0, 400.0);
        // First File item ("New") sits just under the menu bar; the
        // bar bottom is derived from the layout (CSD titlebar included).
        let bar_bottom = app.panes[0].rect.y - TOOLBAR_H;
        app.ui.on_press(30.0, bar_bottom + 15.0);
        app.draw_frame(&ctx, 800.0, 400.0);
        assert_eq!(app.ui.open_menu, None, "dropdown closes after a click");
        assert_eq!(app.panes[0].tabs.len(), 2, "the item's action ran");
    }

    #[test]
    fn tiny_window_renders_without_panic() {
        let store = temp_store("tiny");
        let mut app = App::new(store, false, true, &[]);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        // Sizes below the scrollbar's 24px minimum grab and below the
        // fixed chrome must lay out without panicking.
        for w in [40.0, 100.0, 300.0, 800.0] {
            for h in [30.0, 60.0, 120.0, 600.0] {
                app.ui.open_menu = None;
                app.draw_frame(&ctx, w, h);
                app.ui.open_menu = Some("Encoding".into());
                app.draw_frame(&ctx, w, h);
            }
        }
    }

    #[test]
    fn click_outside_menu_closes_dropdown() {
        let store = temp_store("menuoutside");
        let mut app = App::new(store, false, true, &[]);
        app.ui.open_menu = Some("Encoding".into());
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 400).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 800.0, 400.0);
        assert_eq!(app.ui.open_menu.as_deref(), Some("Encoding"));
        // A click in the editor is claimed by the editor, but it must
        // still dismiss the menu.
        let er = app.panes[0].editor_rect;
        app.ui.on_press(er.x + 100.0, er.y + 60.0);
        app.draw_frame(&ctx, 800.0, 400.0);
        assert_eq!(app.ui.open_menu, None, "outside click closes the menu");
    }

    #[test]
    fn context_menu_item_click_reaches_menu() {
        let store = temp_store("ctxclick");
        let mut app = App::new(store, false, true, &[]);
        {
            let doc = app.active_doc_mut().unwrap();
            doc.insert("hello world");
            doc.anchor = Some(Pos::new(0, 0));
            doc.caret = Pos::new(0, 5);
        }
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 500).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 800.0, 500.0);
        let er = app.panes[0].editor_rect;
        app.ui.on_right_press(er.x + 120.0, er.y + 80.0);
        app.draw_frame(&ctx, 800.0, 500.0);
        assert!(app.ctx_menu.is_some(), "right-click opens the menu");
        // Copy is the 5th entry: Undo, Redo, Sep, Cut, Copy.
        let r = ctx_menu_rect(app.ctx_menu.as_ref().unwrap(), 800.0, 500.0);
        let copy_y = r.y + 4.0 + 24.0 + 24.0 + 9.0 + 24.0 + 12.0;
        app.ui.on_press(r.x + 60.0, copy_y);
        app.draw_frame(&ctx, 800.0, 500.0);
        assert!(app.ctx_menu.is_none(), "the item click closes the menu");
        let doc = app.active_doc().unwrap();
        assert_eq!(doc.caret, Pos::new(0, 5), "editor did not steal the click");
        assert_eq!(doc.anchor, Some(Pos::new(0, 0)), "selection preserved");
    }

    #[test]
    fn tab_context_menu_mirrors_the_clicked_tab() {
        // The tab right-click menu offers Mirror to Other View for
        // the clicked tab (not just the active one, which the Tabs
        // menu covers).
        let store = temp_store("tabmirror");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut()
            .unwrap()
            .insert("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa firsttab\n");
        app.new_tab_in(0);
        app.active_doc_mut()
            .unwrap()
            .insert("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb secondtab\n");
        let second_id = app.panes[0].tabs[1].doc_id;
        app.split_pane(SplitDir::Row);
        app.active_pane = 0;
        app.panes[0].active = 0; // second tab is NOT active
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 500).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 900.0, 500.0);
        let strip = app.panes[0].strip_rect;
        // Right-click the second tab header (first tab is ~wide).
        app.ui.on_right_press(strip.x + 290.0, strip.y + 15.0);
        app.draw_frame(&ctx, 900.0, 500.0);
        let menu = app.ctx_menu.as_ref().expect("tab menu opens");
        let action = menu
            .items
            .iter()
            .find_map(|it| match it {
                CtxItem::Act { label, action, .. } if *label == "Mirror to Other View" => {
                    Some(action.clone())
                }
                _ => None,
            })
            .expect("tab menu offers Mirror to Other View");
        assert!(matches!(action, Action::MirrorTabAt(0, 1)));
        app.exec_action(action);
        assert_eq!(app.docs.refs(second_id), 2);
        assert!(
            app.panes[1].tabs.iter().any(|t| t.doc_id == second_id),
            "clicked (inactive) tab mirrored into the other pane"
        );
        assert_eq!(
            app.tab_doc(
                1,
                app.panes[1]
                    .tabs
                    .iter()
                    .position(|t| t.doc_id == second_id)
                    .unwrap()
            )
            .unwrap()
            .text(),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb secondtab\n"
        );
    }

    #[test]
    fn backup_throttling() {
        use std::time::Duration;
        assert!(backup_allowed(false, None));
        assert!(backup_allowed(true, None));
        // Small buffers: always.
        assert!(backup_allowed(false, Some(Duration::from_millis(10))));
        // Large buffers: at most every 5 s.
        assert!(!backup_allowed(true, Some(Duration::from_millis(10))));
        assert!(!backup_allowed(true, Some(Duration::from_secs(4))));
        assert!(backup_allowed(true, Some(Duration::from_secs(5))));
    }

    #[test]
    fn open_hit_jumps_to_line() {
        let dir = std::env::temp_dir().join(format!("waypad-hit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f.txt");
        std::fs::write(&file, "aaa\nbbb target\n").unwrap();
        let store = temp_store("hit");
        let mut app = App::new(store, false, true, &[]);
        app.find.query = "target".into();
        app.find.hits = waypad_core::find_in_files(&dir, "target", &Default::default());
        assert_eq!(app.find.hits.len(), 1);
        app.exec_action(Action::OpenHit(0));
        let doc = app.active_doc().unwrap();
        // The match is selected: anchor at its start, caret at its end.
        assert_eq!(doc.caret.line, 1);
        assert_eq!(doc.anchor, Some(Pos::new(1, 4)));
        assert_eq!(doc.caret, Pos::new(1, 10));
        assert_eq!(doc.selected_text().unwrap(), "target");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reload_tab_refreshes_content() {
        let dir = std::env::temp_dir().join(format!("waypad-rel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("r.txt");
        std::fs::write(&file, "old").unwrap();
        let store = temp_store("rel");
        let mut app = App::new(store, false, true, &[]);
        app.open_path(&file);
        app.active_doc_mut().unwrap().insert("dirty ");
        assert!(app.active_doc().unwrap().dirty);
        std::fs::write(&file, "new content").unwrap();
        let (pi, ti) = (app.active_pane, app.panes[app.active_pane].active);
        app.reload_tab(pi, ti);
        let doc = app.active_doc().unwrap();
        assert_eq!(doc.text(), "new content");
        assert!(!doc.dirty);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopen_closed_tab() {
        let store = temp_store("reopen");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("keep me");
        app.close_tab_now(0, 0);
        // The pane got a fresh buffer, the old one is in the history.
        assert_eq!(app.panes[0].tabs.len(), 1);
        assert_ne!(app.active_doc().unwrap().text(), "keep me");
        app.exec_action(Action::ReopenClosedTab);
        let doc = app.active_doc().unwrap();
        assert_eq!(doc.text(), "keep me");
        assert!(doc.dirty);
        // History is consumed.
        app.exec_action(Action::ReopenClosedTab);
        assert!(app.closed_tabs.is_empty() || app.panes[0].tabs.len() <= 2);
    }

    #[test]
    fn pane_cycle_helper() {
        assert_eq!(next_pane(&[0, 1, 2], 1, true), 2);
        assert_eq!(next_pane(&[0, 1, 2], 2, true), 0);
        assert_eq!(next_pane(&[0, 1, 2], 0, false), 2);
        assert_eq!(next_pane(&[5], 5, true), 5);
        assert_eq!(next_pane(&[], 3, true), 3);
    }

    #[test]
    fn save_all_saves_file_tabs() {
        let dir = std::env::temp_dir().join(format!("waypad-sa-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("s.txt");
        std::fs::write(&file, "old").unwrap();
        let store = temp_store("saveall");
        let mut app = App::new(store, false, true, &[]);
        app.open_path(&file);
        app.active_doc_mut().unwrap().insert("new ");
        app.new_tab_in(0);
        app.active_doc_mut().unwrap().insert("scratch");
        app.exec_action(Action::SaveAll);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new old");
        // The untitled buffer stays dirty (nothing to save it to).
        assert!(app.panes[0]
            .tabs
            .iter()
            .any(|t| t.doc(&app.docs).dirty && t.doc(&app.docs).path.is_none()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_all_in_all_documents() {
        let store = temp_store("rad");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("foo bar foo");
        app.new_tab_in(0);
        app.active_doc_mut().unwrap().insert("foo only");
        app.find.query = "foo".into();
        app.find.replacement = "X".into();
        app.exec_action(Action::ReplaceAllDocs);
        assert_eq!(app.panes[0].tabs[0].doc(&app.docs).text(), "X bar X");
        assert_eq!(app.panes[0].tabs[1].doc(&app.docs).text(), "X only");
        // Case sensitivity is honoured.
        app.find.query = "x".into();
        app.find.match_case = true;
        app.exec_action(Action::ReplaceAllDocs);
        assert_eq!(app.panes[0].tabs[0].doc(&app.docs).text(), "X bar X");
    }

    #[test]
    fn tab_accessors_resolve_documents() {
        let store = temp_store("acc");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("one");
        app.new_tab_in(0);
        app.active_doc_mut().unwrap().insert("two");
        assert_eq!(app.tab_doc(0, 0).unwrap().text(), "one");
        assert_eq!(app.tab_doc(0, 1).unwrap().text(), "two");
        assert_eq!(app.active_doc().unwrap().text(), "two");
        // The caret of tab 0 sits at the end after typing "one".
        app.tab_doc_mut(0, 0).unwrap().insert("!");
        assert_eq!(app.tab_doc(0, 0).unwrap().text(), "one!");
        assert!(app.tab_doc(9, 0).is_none());
        assert!(app.tab_doc_mut(0, 9).is_none());
    }

    #[test]
    fn gutter_click_toggles_bookmark() {
        let store = temp_store("gut");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("a\nb\nc\nd\n");
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 400).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 400.0);
        }
        let rect = app.panes[0].editor_rect;
        // Press in the bookmark margin at the top of the view (past
        // the 8px CSD resize edge).
        app.ui.on_press(rect.x + 12.0, rect.y + 2.0);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 400.0);
        }
        assert!(
            app.panes[0].tabs[0].bookmarks.contains(&0),
            "bookmark on line 0"
        );
        // Second click toggles it off.
        app.ui.on_press(rect.x + 12.0, rect.y + 2.0);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 400.0);
        }
        assert!(!app.panes[0].tabs[0].bookmarks.contains(&0));
    }

    #[test]
    fn double_click_empty_tab_strip_opens_tab() {
        let store = temp_store("dblstrip");
        let mut app = App::new(store, false, true, &[]);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 700, 400).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 700.0, 400.0);
        }
        let strip = app.panes[0].strip_rect;
        app.press_double = true;
        app.ui
            .on_press(strip.right() - 200.0, strip.y + strip.h / 2.0);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 700.0, 400.0);
        }
        assert_eq!(app.panes[0].tabs.len(), 2);
    }

    #[test]
    fn context_menu_draws_separators() {
        let store = temp_store("ctxsep");
        let mut app = App::new(store, false, true, &[]);
        app.ctx_menu = Some(CtxMenu {
            x: 40.0,
            y: 40.0,
            items: vec![
                CtxItem::act("One", Action::SelectAll, true),
                CtxItem::Sep,
                CtxItem::act("Two", Action::SelectAll, true),
            ],
        });
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 300, 200).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 300.0, 200.0);
        }
        let r = ctx_menu_rect(app.ctx_menu.as_ref().unwrap(), 300.0, 200.0);
        // ARGB32 on little-endian: bytes are B,G,R,A.
        let stride = surf.stride() as usize;
        let data = surf.data().unwrap();
        let px = |x: usize, y: usize| {
            let i = y * stride + x * 4;
            (data[i + 2], data[i + 1], data[i])
        };
        let bg = px((r.x + r.w / 2.0) as usize, (r.y + r.h - 2.0) as usize);
        // The separator sits after the first 24px item, line at +4.5.
        let sep_y = (r.y + 4.0 + 24.0 + 4.5) as usize;
        let drawn = ((r.x + 16.0) as usize..(r.right() - 16.0) as usize)
            .any(|x| px(x, sep_y) != bg || px(x, sep_y + 1) != bg);
        assert!(drawn, "separator line between menu groups");
    }

    #[test]
    fn file_choice_completes_open_save_and_copy() {
        let store = temp_store("filechoice");
        let mut app = App::new(store, false, true, &[]);
        let dir = std::env::temp_dir().join(format!("waypad-choice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x.txt");
        std::fs::write(&f, "hi").unwrap();
        // Open: the file becomes the active tab.
        app.complete_file_choice(f.clone(), FileMode::Open, None, false);
        assert_eq!(app.active_doc().unwrap().path.as_deref(), Some(f.as_path()));
        assert_eq!(app.active_doc().unwrap().text(), "hi");
        // Save a copy: the original is untouched, the copy exists.
        let at = (0, app.panes[0].active);
        let copy = dir.join("copy.txt");
        app.complete_file_choice(copy.clone(), FileMode::SaveCopy, Some(at), false);
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "hi");
        // Save as: the tab now points at the new path and closes when
        // asked to.
        let moved = dir.join("moved.txt");
        let tabs = app.panes[0].tabs.len();
        app.complete_file_choice(moved.clone(), FileMode::SaveAs, Some(at), true);
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "hi");
        // The saved tab closed; a fresh untitled tab takes over when
        // the pane would otherwise be empty.
        assert_eq!(
            app.panes[0].tabs.len(),
            (tabs - 1).max(1),
            "closed after save"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_picker_draws_offscreen() {
        let store = temp_store("fpdraw");
        let mut app = App::new(store, false, true, &[]);
        app.open_files_dialog();
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 600.0);
        }
        assert!(app.dialog.is_some(), "picker stays open");
        // Sorted state: clicking the Size header shows the arrow.
        // (Sort applies after the click's frame; the follow-up frame
        // that the app loop draws next is the one captured here.)
        app.ui.on_press(PICKER_SORT_SIZE.0, PICKER_SORT_SIZE.1);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 600.0);
            app.draw_frame(&ctx, 800.0, 600.0);
        }
        let mut f = std::fs::File::create("/tmp/waypad-filepicker-sorted.png").unwrap();
        surf.write_to_png(&mut f).unwrap();
        // The save flavour draws too (target tab, prefilled name).
        app.open_save_dialog(0, 0, FileMode::SaveAs);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 600.0);
        }
        let mut f = std::fs::File::create("/tmp/waypad-filepicker.png").unwrap();
        surf.write_to_png(&mut f).unwrap();
    }

    fn picker_test_app(tag: &str) -> (App, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "waypad-picker-{tag}-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), "hello\n").unwrap();
        let store = temp_store(tag);
        let mut app = App::new(store, false, true, &[]);
        app.dialog = Some(Dialog::FilePicker {
            picker: waypad_core::filepicker::FilePicker::new(dir.clone()),
            mode: FileMode::Open,
            target: None,
            name: String::new(),
            list_scroll: 0.0,
            close_after: false,
            suppress_double: false,
        });
        (app, dir)
    }

    // Picker geometry at 800x600 (560x480 dialog centred): the
    // "hello.txt" row (entry 1, after ".."), the Open button, and
    // the Name/Size header centres.
    const PICKER_ROW: (f64, f64) = (400.0, 171.0);
    const PICKER_OPEN: (f64, f64) = (538.0, 511.0);
    const PICKER_SORT_NAME: (f64, f64) = (300.0, 127.0);
    const PICKER_SORT_SIZE: (f64, f64) = (622.0, 127.0);

    #[test]
    fn picker_single_click_selects_double_click_opens() {
        let (mut app, dir) = picker_test_app("dblopen");
        let file = dir.join("hello.txt");
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 800.0, 600.0);
        // Single click: selects the file and fills the name field,
        // the dialog stays open.
        app.ui.on_press(PICKER_ROW.0, PICKER_ROW.1);
        app.draw_frame(&ctx, 800.0, 600.0);
        match &app.dialog {
            Some(Dialog::FilePicker { name, .. }) => assert_eq!(name, "hello.txt"),
            _ => panic!("picker should stay open after a single click"),
        }
        assert_ne!(
            app.active_doc().unwrap().path.as_deref(),
            Some(file.as_path())
        );
        // Double-click (a press whose double flag is set): opens the
        // file immediately.
        app.press_double = true;
        app.ui.on_press(PICKER_ROW.0, PICKER_ROW.1);
        app.draw_frame(&ctx, 800.0, 600.0);
        assert!(app.dialog.is_none(), "double-click closes the picker");
        assert_eq!(
            app.active_doc().unwrap().path.as_deref(),
            Some(file.as_path())
        );
        assert_eq!(app.active_doc().unwrap().text(), "hello\n");
        // The frame that opened the file was drawn before the open
        // executed, so a follow-up frame must already be scheduled
        // (otherwise the new tab waits for the next input event).
        assert!(app.dirty, "opening must schedule a redraw");
        // ...and that follow-up frame terminates (no redraw loop).
        app.dirty = false;
        app.draw_frame(&ctx, 800.0, 600.0);
        assert!(!app.dirty, "a quiet frame must not schedule another");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn picker_open_button_opens_and_schedules_redraw() {
        let (mut app, dir) = picker_test_app("openbtn");
        let file = dir.join("hello.txt");
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 800.0, 600.0);
        app.ui.on_press(PICKER_ROW.0, PICKER_ROW.1);
        app.draw_frame(&ctx, 800.0, 600.0);
        // Buttons arm on press and fire on release inside.
        app.ui.on_press(PICKER_OPEN.0, PICKER_OPEN.1);
        app.draw_frame(&ctx, 800.0, 600.0);
        app.ui.on_release(PICKER_OPEN.0, PICKER_OPEN.1);
        app.draw_frame(&ctx, 800.0, 600.0);
        assert!(app.dialog.is_none());
        assert_eq!(
            app.active_doc().unwrap().path.as_deref(),
            Some(file.as_path())
        );
        assert!(app.dirty, "opening must schedule a redraw");
        app.dirty = false;
        app.draw_frame(&ctx, 800.0, 600.0);
        assert!(!app.dirty, "a quiet frame must not schedule another");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn picker_sort_headers_toggle_sort_mode() {
        use waypad_core::filepicker::SortField;
        let (mut app, dir) = picker_test_app("sorthead");
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        let sort_state = |app: &App| match &app.dialog {
            Some(Dialog::FilePicker { picker, .. }) => (picker.sort_field, picker.sort_ascending),
            _ => panic!("picker should be open"),
        };
        app.draw_frame(&ctx, 800.0, 600.0);
        assert_eq!(sort_state(&app), (None, true), "unsorted by default");
        app.ui.on_press(PICKER_SORT_SIZE.0, PICKER_SORT_SIZE.1);
        app.draw_frame(&ctx, 800.0, 600.0);
        assert_eq!(sort_state(&app), (Some(SortField::Size), true));
        app.ui.on_press(PICKER_SORT_SIZE.0, PICKER_SORT_SIZE.1);
        app.draw_frame(&ctx, 800.0, 600.0);
        assert_eq!(sort_state(&app), (Some(SortField::Size), false));
        app.ui.on_press(PICKER_SORT_NAME.0, PICKER_SORT_NAME.1);
        app.draw_frame(&ctx, 800.0, 600.0);
        assert_eq!(sort_state(&app), (Some(SortField::Name), true));
        assert!(app.dialog.is_some(), "sorting keeps the picker open");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn picker_keyboard_navigation_opens_file() {
        use xkbcommon::xkb::keysyms::{KEY_Down, KEY_Return, KEY_Up};
        let (mut app, dir) = picker_test_app("kbnav");
        let file = dir.join("hello.txt");
        // Mirror open_files_dialog: the name field owns the keyboard.
        app.ui.focus_field("fp_name", 0, true);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        let key = |sym: u32| crate::ui::KeyEv {
            sym,
            ctrl: false,
            shift: false,
            utf8: String::new(),
        };
        let state = |app: &App| match &app.dialog {
            Some(Dialog::FilePicker { picker, name, .. }) => (picker.selected, name.clone()),
            _ => panic!("picker should be open"),
        };
        app.draw_frame(&ctx, 800.0, 600.0);
        // Down from no selection lands on the first entry ("..").
        app.ui.push_key(key(KEY_Down));
        app.draw_frame(&ctx, 800.0, 600.0);
        assert_eq!(state(&app), (Some(0), "..".to_string()));
        app.ui.push_key(key(KEY_Down));
        app.draw_frame(&ctx, 800.0, 600.0);
        assert_eq!(state(&app), (Some(1), "hello.txt".to_string()));
        // Clamped at both ends.
        app.ui.push_key(key(KEY_Down));
        app.draw_frame(&ctx, 800.0, 600.0);
        assert_eq!(state(&app).0, Some(1));
        app.ui.push_key(key(KEY_Up));
        app.draw_frame(&ctx, 800.0, 600.0);
        assert_eq!(state(&app), (Some(0), "..".to_string()));
        app.ui.push_key(key(KEY_Up));
        app.draw_frame(&ctx, 800.0, 600.0);
        assert_eq!(state(&app).0, Some(0));
        // Enter on the file opens it.
        app.ui.push_key(key(KEY_Down));
        app.draw_frame(&ctx, 800.0, 600.0);
        app.ui.push_key(key(KEY_Return));
        app.draw_frame(&ctx, 800.0, 600.0);
        assert!(app.dialog.is_none(), "Enter opens the selected file");
        assert_eq!(
            app.active_doc().unwrap().path.as_deref(),
            Some(file.as_path())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_size_scales_units() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(936), "936 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1024), "1K");
        assert_eq!(format_size(1536), "1.5K");
        assert_eq!(format_size(65_400), "63.9K");
        assert_eq!(format_size(1_048_576), "1M");
        assert_eq!(format_size(2_500_000), "2.4M");
    }

    #[test]
    fn ctrl_d_action_selects_word_then_adds_occurrences() {
        let store = temp_store("ctrld");
        let mut app = App::new(store, false, true, &[]);
        {
            let doc = app.active_doc_mut().unwrap();
            doc.insert("foo bar foo baz foo");
            doc.set_caret(Pos::new(0, 1), false);
        }
        // First press: word selected, still one cursor.
        app.exec_action(Action::NextOccurrence);
        let doc = app.active_doc().unwrap();
        assert_eq!(doc.cursor_count(), 1);
        assert_eq!(
            doc.selection_range(),
            Some((Pos::new(0, 0), Pos::new(0, 3)))
        );
        // Following presses add one occurrence each.
        app.exec_action(Action::NextOccurrence);
        assert_eq!(app.active_doc().unwrap().cursor_count(), 2);
        app.exec_action(Action::NextOccurrence);
        assert_eq!(app.active_doc().unwrap().cursor_count(), 3);
        app.exec_action(Action::NextOccurrence);
        assert_eq!(app.active_doc().unwrap().cursor_count(), 3, "no fourth foo");
    }

    #[test]
    fn wrap_arrows_move_all_cursors() {
        let store = temp_store("wrapmove");
        let mut app = App::new(store, false, true, &[]);
        app.settings.word_wrap = true;
        app.active_doc_mut().unwrap().insert(&"word ".repeat(60));
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 400).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 400.0);
        }
        {
            let doc = app.active_doc_mut().unwrap();
            doc.set_caret(Pos::new(0, 5), false);
            doc.add_cursor(Pos::new(0, 10), None);
        }
        assert!(
            app.wrap_move_cursors(false, false),
            "both cursors move visually"
        );
        let carets = app.active_doc().unwrap().all_carets();
        assert_eq!(carets.len(), 2);
        assert!(
            carets[0].col > 5 && carets[1].col > 10,
            "moved down a visual row: {carets:?}"
        );
        assert_ne!(carets[0], carets[1]);
        // Shift extends every cursor's selection. The two extended
        // regions overlap on the next row, so they merge into one
        // (Sublime does the same).
        assert!(app.wrap_move_cursors(false, true));
        let sels = app.active_doc().unwrap().all_selections();
        assert_eq!(sels.len(), 1, "overlapping shift regions merge: {sels:?}");
        assert!(sels[0].0 < sels[0].1);
    }

    #[test]
    fn double_click_selects_whole_word() {
        let store = temp_store("dblword");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("hello world");
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 400).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 800.0, 400.0);
        let rect = app.panes[0].editor_rect;
        // Find an x that maps into the middle of "hello" (col 2).
        let mut st = crate::ui::UiState::new();
        let ui = crate::ui::Ui::new(&ctx, &mut st);
        let style = crate::editor::EditorStyle::default();
        let mut wrap = crate::editor::WrapCache::new();
        let y = rect.y + 5.0;
        let mut px = rect.x + 40.0;
        for x in (rect.x as i32..(rect.x + 300.0) as i32).map(f64::from) {
            let p = crate::editor::pos_at_point(
                &ui,
                app.panes[0].tabs[0].doc(&app.docs),
                rect,
                0.0,
                0.0,
                &style,
                &mut wrap,
                x,
                y,
            );
            if p.line == 0 && p.col == 2 {
                px = x;
                break;
            }
        }
        app.left_down = true;
        app.on_pointer_press(px, y, true);
        app.ui.on_press(px, y);
        app.draw_frame(&ctx, 800.0, 400.0);
        app.left_down = false;
        let doc = app.active_doc().unwrap();
        let (lo, hi) = doc.selection_range().expect("a selection exists");
        assert_eq!(doc.buffer.slice(lo, hi), "hello");
    }

    #[test]
    fn bookmark_navigation() {
        let set: std::collections::BTreeSet<usize> = [3usize, 10, 42].into_iter().collect();
        assert_eq!(next_bookmark(&set, 0, true), Some(3));
        assert_eq!(next_bookmark(&set, 3, true), Some(10));
        // Wrap forward and backward.
        assert_eq!(next_bookmark(&set, 42, true), Some(3));
        assert_eq!(next_bookmark(&set, 3, false), Some(42));
        assert_eq!(next_bookmark(&set, 20, false), Some(10));
        assert_eq!(
            next_bookmark(&std::collections::BTreeSet::new(), 0, true),
            None
        );
    }

    #[test]
    fn nul_bytes_in_text_do_not_crash_draw() {
        // Files and pastes can contain NUL characters; cairo's
        // text calls panic on them (NUL-terminated strings), so
        // the toolkit swaps them for U+FFFD when measuring and
        // drawing. Regression: opening such a file aborted.
        let store = temp_store("nultext");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut()
            .unwrap()
            .insert("a\0b\0c\nsecond\0line\n");
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 600.0);
            // Caret onto a NUL line, past the NUL: exercises the
            // ensure_visible measurement path too.
            app.active_doc_mut().unwrap().caret = Pos::new(1, 8);
            app.draw_frame(&ctx, 800.0, 600.0);
        }
        // The text itself is untouched in the buffer.
        assert_eq!(app.active_doc().unwrap().text(), "a\0b\0c\nsecond\0line\n");
        // Non-ASCII present too, so x_of_display measures instead
        // of using the ASCII fast path.
        app.active_doc_mut().unwrap().insert("héllo\0wörld");
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 600.0);
        }
    }

    /// Seeded random-input fuzz: drives pointer presses, widget
    /// keys, actions and document edits in random order at random
    /// window sizes (including tiny ones), asserting pane/tab and
    /// caret-bound invariants after every step. Any panic fails
    /// the test. Fixed seeds keep the run deterministic; the PRNG
    /// is a tiny xorshift so the test needs no extra dependencies.
    #[test]
    fn randomized_input_fuzz_keeps_invariants() {
        use waypad_core::Movement;
        use xkbcommon::xkb::keysyms::{
            KEY_BackSpace, KEY_Delete, KEY_Down, KEY_Escape, KEY_Return,
        };

        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn below(&mut self, n: u64) -> u64 {
                self.next() % n
            }
        }
        let sizes: [(f64, f64); 6] = [
            (900.0, 650.0),
            (800.0, 600.0),
            (320.0, 200.0),
            (60.0, 40.0),
            (33.0, 17.0),
            (480.0, 300.0),
        ];
        for seed in 1..=8u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1));
            let store = temp_store(&format!("fuzz{seed}"));
            let mut app = App::new(store, false, true, &[]);
            app.active_doc_mut()
                .unwrap()
                .insert("alpha beta\ngamma delta\nepsilon");
            let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 650).unwrap();
            let (mut w, mut h) = sizes[rng.below(sizes.len() as u64) as usize];
            let moves = [
                Movement::Left,
                Movement::Right,
                Movement::Up,
                Movement::Down,
                Movement::WordLeft,
                Movement::WordRight,
                Movement::Home,
                Movement::End,
                Movement::DocStart,
                Movement::DocEnd,
            ];
            for _step in 0..400 {
                match rng.below(11) {
                    0 => {
                        if let Some(doc) = app.active_doc_mut() {
                            match rng.below(4) {
                                0 => doc.insert("x"),
                                1 => doc.insert("\n"),
                                2 => {
                                    doc.backspace();
                                }
                                _ => {
                                    doc.delete_forward();
                                }
                            }
                        }
                    }
                    1 => {
                        if let Some(doc) = app.active_doc_mut() {
                            let m = moves[rng.below(moves.len() as u64) as usize];
                            doc.move_caret(m, rng.below(2) == 0, 5);
                        }
                    }
                    2 => {
                        if let Some(doc) = app.active_doc_mut() {
                            match rng.below(4) {
                                0 => {
                                    doc.undo();
                                }
                                1 => {
                                    doc.redo();
                                }
                                2 => doc.select_all(),
                                _ => {
                                    doc.delete_selection();
                                }
                            }
                        }
                    }
                    3 => {
                        let (x, y) = (
                            rng.below(w.max(1.0) as u64) as f64,
                            rng.below(h.max(1.0) as u64) as f64,
                        );
                        app.left_down = true;
                        app.on_pointer_press(x, y, rng.below(4) == 0);
                        app.ui.on_press(x, y);
                    }
                    4 => {
                        let (x, y) = (
                            rng.below(w.max(1.0) as u64) as f64,
                            rng.below(h.max(1.0) as u64) as f64,
                        );
                        app.ui.on_release(x, y);
                        app.left_down = false;
                    }
                    5 => {
                        let k = match rng.below(6) {
                            0 => crate::ui::KeyEv {
                                sym: 0x61,
                                ctrl: false,
                                shift: false,
                                utf8: "a".to_string(),
                            },
                            1 => crate::ui::KeyEv {
                                sym: KEY_BackSpace,
                                ctrl: false,
                                shift: false,
                                utf8: String::new(),
                            },
                            2 => crate::ui::KeyEv {
                                sym: KEY_Delete,
                                ctrl: false,
                                shift: false,
                                utf8: String::new(),
                            },
                            3 => crate::ui::KeyEv {
                                sym: KEY_Return,
                                ctrl: false,
                                shift: false,
                                utf8: String::new(),
                            },
                            4 => crate::ui::KeyEv {
                                sym: KEY_Escape,
                                ctrl: false,
                                shift: false,
                                utf8: String::new(),
                            },
                            _ => crate::ui::KeyEv {
                                sym: KEY_Down,
                                ctrl: false,
                                shift: false,
                                utf8: String::new(),
                            },
                        };
                        app.ui.push_key(k);
                    }
                    6 => {
                        let a = match rng.below(13) {
                            0 => Action::NewTabIn(app.active_pane),
                            1 => Action::CloseActiveTab,
                            2 => Action::Undo,
                            3 => Action::Redo,
                            4 => Action::SelectAll,
                            5 => Action::Find,
                            6 => Action::CloseFind,
                            7 | 8 => {
                                if app.panes.len() < 4 {
                                    if rng.below(2) == 0 {
                                        Action::SplitRow
                                    } else {
                                        Action::SplitColumn
                                    }
                                } else {
                                    Action::ClosePane
                                }
                            }
                            9 => Action::ClosePane,
                            10 => Action::NextTab,
                            11 => Action::PrevTab,
                            _ => Action::Open,
                        };
                        app.exec_action(a);
                    }
                    7 => {
                        let s = sizes[rng.below(sizes.len() as u64) as usize];
                        w = s.0;
                        h = s.1;
                    }
                    8 => {
                        app.find.open = rng.below(2) == 0;
                        app.find.query =
                            ["a", "zzz", "line", ""][rng.below(4) as usize].to_string();
                    }
                    _ => {
                        let (x, y) = (
                            rng.below(w.max(1.0) as u64) as f64,
                            rng.below(h.max(1.0) as u64) as f64,
                        );
                        app.ui.on_move(x, y);
                        app.ui.on_wheel(rng.below(3) as i64 - 1);
                    }
                }
                {
                    let ctx = cairo::Context::new(&surf).unwrap();
                    app.draw_frame(&ctx, w, h);
                }
                assert!(app.active_pane < app.panes.len(), "active pane in range");
                for p in &app.panes {
                    assert!(!p.tabs.is_empty(), "every pane keeps a tab");
                    assert!(p.active < p.tabs.len(), "pane active in range");
                    for t in &p.tabs {
                        let lc = t.doc(&app.docs).buffer.line_count();
                        assert!(t.doc(&app.docs).caret.line < lc, "caret line in range");
                        assert!(
                            t.doc(&app.docs).caret.col
                                <= t.doc(&app.docs)
                                    .buffer
                                    .line_len(t.doc(&app.docs).caret.line),
                            "caret col in range"
                        );
                        if let Some(a) = t.doc(&app.docs).anchor {
                            assert!(a.line < lc, "anchor line in range");
                            assert!(
                                a.col <= t.doc(&app.docs).buffer.line_len(a.line),
                                "anchor col in range"
                            );
                        }
                    }
                }
            }
            app.autosave();
            let _snapshot = app.session_snapshot();
        }
    }

    #[test]
    fn huge_file_opens_mapped_and_editable() {
        // One big tmpfs file at a time, across processes too (cargo
        // runs the core and app test binaries concurrently): parallel
        // copies filled /tmp and unrelated tests failed with ENOSPC
        // or SIGBUS on tmpfs page faults.
        let lock_path = std::env::temp_dir().join("waypad-bigtest.lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        unsafe {
            libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock_file), libc::LOCK_EX);
        }
        // Sparse 600 MB file (real text prefix + zero tail) on
        // tmpfs via temp_dir, so the test writes no real data.
        let dir = std::env::temp_dir().join(format!("waypad-huge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.txt");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&path).unwrap();
            f.write_all("hello world this is text\n".repeat(30_000).as_bytes())
                .unwrap();
            f.set_len(600 * 1024 * 1024).unwrap();
        }
        let store = temp_store("huge");
        let mut app = App::new(store, false, true, &[]);
        app.open_path(&path);
        let (readonly, mapped, preview_none, large) = {
            let tab = &app.panes[0].tabs[app.panes[0].active];
            let doc = tab.doc(&app.docs);
            (doc.readonly, doc.mapped, tab.preview.is_none(), tab.large)
        };
        assert!(!readonly, "huge LF file is editable via mmap, not preview");
        assert!(mapped);
        assert!(preview_none);
        assert!(large);
        {
            let doc = app.active_doc_mut().unwrap();
            doc.set_caret(Pos::new(0, 0), false);
            doc.insert("X");
        }
        assert_eq!(
            app.active_doc()
                .unwrap()
                .buffer
                .slice(Pos::new(0, 0), Pos::new(0, 6)),
            "Xhello"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Ignored: the transcoding scan over 600 MB takes ~30 s in a
    // debug build (the plain-UTF-8 huge test is zero-copy by
    // comparison); run with --ignored (ideally --release) to cover
    // the >512 MB open path end to end.
    #[test]
    #[ignore]
    fn huge_utf16_file_opens_mapped_and_editable() {
        // Same serialized-tmpfs pattern as the UTF-8 huge test.
        let lock_path = std::env::temp_dir().join("waypad-bigtest.lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        unsafe {
            libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock_file), libc::LOCK_EX);
        }
        let dir = std::env::temp_dir().join(format!("waypad-huge16-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge16.txt");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&path).unwrap();
            let head = waypad_core::Encoding::Utf16Le
                .encode(&"hello world this is text\n".repeat(10_000), true);
            f.write_all(&head).unwrap();
            // Zero tail: valid U+0000 units, sparse on tmpfs.
            f.set_len(600 * 1024 * 1024).unwrap();
        }
        let store = temp_store("huge16");
        let mut app = App::new(store, false, true, &[]);
        app.open_path(&path);
        let (readonly, mapped, preview_none, large, enc_le, first_line) = {
            let tab = &app.panes[0].tabs[app.panes[0].active];
            let doc = tab.doc(&app.docs);
            (
                doc.readonly,
                doc.mapped,
                tab.preview.is_none(),
                tab.large,
                doc.encoding == waypad_core::Encoding::Utf16Le,
                doc.buffer.line(0).into_owned(),
            )
        };
        assert!(
            !readonly,
            "huge UTF-16 file is editable via transcoded mmap, not preview"
        );
        assert!(mapped);
        assert!(preview_none);
        assert!(large);
        assert!(enc_le);
        assert_eq!(first_line, "hello world this is text");
        {
            let doc = app.active_doc_mut().unwrap();
            doc.set_caret(Pos::new(0, 0), false);
            doc.insert("X");
        }
        assert_eq!(
            app.active_doc()
                .unwrap()
                .buffer
                .slice(Pos::new(0, 0), Pos::new(0, 6)),
            "Xhello"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Ignored for the same debug-cost reason as the UTF-16 test.
    #[test]
    #[ignore]
    fn huge_crlf_bom_and_latin1_files_open_mapped_and_editable() {
        let lock_path = std::env::temp_dir().join("waypad-bigtest.lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .unwrap();
        unsafe {
            libc::flock(std::os::fd::AsRawFd::as_raw_fd(&lock_file), libc::LOCK_EX);
        }
        let dir = std::env::temp_dir().join(format!("waypad-hugeenc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // UTF-8 BOM + CRLF, 600 MB sparse.
        let crlf_path = dir.join("huge-crlf.txt");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&crlf_path).unwrap();
            f.write_all(b"\xEF\xBB\xBF").unwrap();
            f.write_all("hello world this is text\r\n".repeat(10_000).as_bytes())
                .unwrap();
            f.set_len(600 * 1024 * 1024).unwrap();
        }
        // Latin-1 ("café" per line), 600 MB sparse.
        let lat_path = dir.join("huge-lat.txt");
        {
            use std::io::Write;
            let mut f = std::fs::File::create(&lat_path).unwrap();
            let mut line = b"caf\xE9 line\r\n".to_vec();
            let mut head = Vec::new();
            for _ in 0..10_000 {
                head.extend_from_slice(&line);
            }
            line.clear();
            f.write_all(&head).unwrap();
            f.set_len(600 * 1024 * 1024).unwrap();
        }
        let store = temp_store("hugeenc");
        let mut app = App::new(store, false, true, &[]);
        app.open_path(&crlf_path);
        {
            let tab = &app.panes[0].tabs[app.panes[0].active];
            let doc = tab.doc(&app.docs);
            assert!(
                doc.mapped && !doc.readonly,
                "huge BOM/CRLF UTF-8 is mapped-editable"
            );
            assert!(doc.bom);
            assert_eq!(doc.line_ending, waypad_core::LineEnding::Crlf);
            assert!(tab.preview.is_none());
            assert_eq!(doc.buffer.line(0), "hello world this is text");
        }
        app.open_path(&lat_path);
        {
            let tab = &app.panes[0].tabs[app.panes[0].active];
            let doc = tab.doc(&app.docs);
            assert!(
                doc.mapped && !doc.readonly,
                "huge Latin-1 is mapped-editable"
            );
            assert_eq!(doc.encoding, waypad_core::Encoding::Latin1);
            assert!(tab.preview.is_none());
            assert_eq!(doc.buffer.line(0), "caf\u{E9} line");
        }
        {
            let doc = app.active_doc_mut().unwrap();
            doc.set_caret(Pos::new(0, 0), false);
            doc.insert("X");
        }
        assert_eq!(
            app.active_doc()
                .unwrap()
                .buffer
                .slice(Pos::new(0, 0), Pos::new(0, 6)),
            "Xcaf\u{E9} "
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_tabs_can_share_one_document() {
        // The point of the DocId migration: two tabs can hold the
        // same document. Edits through one are visible in the
        // other; closing one keeps the document alive (the reopen
        // history holds a reference) until the history evicts it.
        let store = temp_store("sharedoc");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("shared");
        let id = app.panes[0].tabs[0].doc_id;
        let rev = app.active_doc().unwrap().revision;
        assert_eq!(app.docs.acquire(id), Some(id));
        assert!(app.docs.is_shared(id));
        app.panes[0].tabs.push(Tab::new(id, rev));
        app.tab_doc_mut(0, 1).unwrap().insert("X");
        assert_eq!(app.tab_doc(0, 0).unwrap().text(), "sharedX");
        assert_eq!(app.tab_doc(0, 1).unwrap().text(), "sharedX");
        // Close the second tab with an empty reopen history: the
        // history takes the closed tab (and its reference), then
        // immediately evicts it, leaving the first tab's reference.
        app.closed_cap = 0;
        app.close_tab_now(0, 1);
        assert_eq!(app.docs.refs(id), 1);
        assert_eq!(app.tab_doc(0, 0).unwrap().text(), "sharedX");
        // Closing the last tab keeps it in history (cap is 0, so it
        // is evicted at once) and the store frees the document; the
        // fresh replacement tab gets a live document (reusing the
        // freed slot, with a single reference again).
        app.close_tab_now(0, 0);
        assert_eq!(app.docs.refs(id), 1, "slot reused by the fresh tab");
        assert_eq!(app.active_doc().unwrap().text(), "");
    }

    /// Seeded random-input fuzz with a visual check after every step:
    /// the frame must actually paint (many distinct colors, not a blank
    /// or single-color surface). Every 10th frame is saved to
    /// /tmp/waypad-visual/ for eyeballing. Any panic fails the test.
    #[test]
    fn randomized_visual_fuzz() {
        use waypad_core::Movement;
        use xkbcommon::xkb::keysyms::{
            KEY_BackSpace, KEY_Delete, KEY_Down, KEY_Escape, KEY_Left, KEY_Return, KEY_Right,
            KEY_Up,
        };

        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn below(&mut self, n: u64) -> u64 {
                self.next() % n
            }
        }
        let outdir = std::env::temp_dir().join("waypad-visual");
        let _ = std::fs::remove_dir_all(&outdir);
        std::fs::create_dir_all(&outdir).unwrap();
        let sizes: [(f64, f64); 5] = [
            (900.0, 650.0),
            (800.0, 600.0),
            (320.0, 200.0),
            (60.0, 40.0),
            (480.0, 300.0),
        ];
        let moves = [
            Movement::Left,
            Movement::Right,
            Movement::Up,
            Movement::Down,
            Movement::WordLeft,
            Movement::WordRight,
            Movement::Home,
            Movement::End,
        ];
        let mut min_colors = usize::MAX;
        for seed in 1..=2u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(7));
            let store = temp_store(&format!("vfuzz{seed}"));
            let mut app = App::new(store, false, true, &[]);
            app.active_doc_mut()
                .unwrap()
                .insert("alpha beta\ngamma delta\nepsilon zeta");
            let (mut w, mut h) = sizes[rng.below(sizes.len() as u64) as usize];
            let mut saved_narrow = false;
            for step in 0..30 {
                match rng.below(9) {
                    0 => app
                        .active_doc_mut()
                        .unwrap()
                        .insert(["x", "\n", "word "][rng.below(3) as usize]),
                    1 => {
                        app.active_doc_mut().unwrap().move_caret(
                            moves[rng.below(moves.len() as u64) as usize],
                            rng.below(2) == 0,
                            3,
                        );
                    }
                    2 => {
                        let (x, y) = (
                            rng.below(w.max(1.0) as u64) as f64,
                            rng.below(h.max(1.0) as u64) as f64,
                        );
                        app.left_down = true;
                        app.on_pointer_press(x, y, rng.below(4) == 0);
                        app.ui.on_press(x, y);
                    }
                    3 => {
                        let (x, y) = (
                            rng.below(w.max(1.0) as u64) as f64,
                            rng.below(h.max(1.0) as u64) as f64,
                        );
                        app.ui.on_release(x, y);
                        app.left_down = false;
                    }
                    4 => {
                        use crate::ui::KeyEv;
                        let (sym, utf8) = match rng.below(6) {
                            0 => (0x61, "a"),
                            1 => (KEY_BackSpace, ""),
                            2 => (KEY_Delete, ""),
                            3 => (KEY_Return, ""),
                            4 => (KEY_Escape, ""),
                            _ => (KEY_Down, ""),
                        };
                        app.ui.push_key(KeyEv {
                            sym,
                            ctrl: false,
                            shift: false,
                            utf8: utf8.to_string(),
                        });
                    }
                    5 => {
                        let a = match rng.below(8) {
                            0 => Action::NextOccurrence,
                            1 => Action::Undo,
                            2 => Action::Redo,
                            3 => Action::SplitRow,
                            4 => Action::ClosePane,
                            5 => Action::Find,
                            6 => Action::ToggleTheme,
                            _ => Action::About,
                        };
                        app.exec_action(a);
                    }
                    6 => {
                        let s = sizes[rng.below(sizes.len() as u64) as usize];
                        w = s.0;
                        h = s.1;
                    }
                    7 => {
                        app.find.open = rng.below(2) == 0;
                        app.find.query =
                            ["a", "zzz", "line", ""][rng.below(4) as usize].to_string();
                    }
                    _ => {
                        let (x, y) = (
                            rng.below(w.max(1.0) as u64) as f64,
                            rng.below(h.max(1.0) as u64) as f64,
                        );
                        app.ui.on_move(x, y);
                        app.ui.on_wheel(rng.below(3) as i64 - 1);
                    }
                }
                // A surface exactly the frame size: no stale pixels
                // from earlier frames leak into the analysis/saves.
                let mut surf =
                    cairo::ImageSurface::create(cairo::Format::ARgb32, w as i32, h as i32).unwrap();
                {
                    let ctx = cairo::Context::new(&surf).unwrap();
                    app.draw_frame(&ctx, w, h);
                }
                surf.flush();
                let distinct = {
                    let data = surf.data().unwrap();
                    data.chunks_exact(4)
                        .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                        .collect::<std::collections::HashSet<_>>()
                        .len()
                };
                min_colors = min_colors.min(distinct);
                assert!(
                    distinct >= 8,
                    "seed {seed} step {step}: frame looks blank ({distinct} distinct colors)"
                );
                if step % 10 == 0 || (w < 400.0 && !saved_narrow) {
                    saved_narrow = saved_narrow || w < 400.0;
                    let name = outdir.join(format!("s{seed}-{step:02}.png"));
                    let mut f = std::fs::File::create(&name).unwrap();
                    surf.write_to_png(&mut f).unwrap();
                }
            }
        }
        eprintln!("visual fuzz: min distinct colors per frame = {min_colors}");
    }

    /// README screenshot: a neutral scene (file names only, no paths,
    /// no dialogs, no open menus - nothing private can leak in).
    /// Ignored by default; regenerate with
    /// `cargo test -p waypad readme_screenshot -- --ignored`
    /// and copy /tmp/waypad-readme.png to docs/screenshot.png.
    #[test]
    #[ignore]
    fn readme_screenshot() {
        for dark in [false, true] {
            let store = temp_store(&format!("readme-{dark}"));
            let mut app = App::new(store, false, true, &[]);
            app.settings.dark_theme = dark;
            {
                let doc = app.active_doc_mut().unwrap();
                doc.insert(
                    "fn main() {\n    let greeting = \"hello, waypad\";\n    println!(\"{greeting}\");\n}\n",
                );
                doc.path = Some(std::path::PathBuf::from("demo.rs"));
                doc.set_caret(Pos::new(1, 8), false);
            }
            app.new_tab_in(0);
            {
                let doc = app.active_doc_mut().unwrap();
                doc.insert("# Notes\n\n- persistent buffers\n- fast on large files\n");
                doc.path = Some(std::path::PathBuf::from("notes.md"));
                doc.set_caret(Pos::new(3, 5), false);
            }
            app.panes[0].active = 0;
            // 2x like a HiDPI display: GitHub shows it at half size,
            // so the glyphs stay crisp instead of blurry.
            let scale = 2.0;
            let (w, h) = (1000.0, 640.0);
            let mut surf = cairo::ImageSurface::create(
                cairo::Format::ARgb32,
                (w * scale) as i32,
                (h * scale) as i32,
            )
            .unwrap();
            {
                let ctx = cairo::Context::new(&surf).unwrap();
                ctx.scale(scale, scale);
                app.draw_frame(&ctx, w, h);
            }
            let path = if dark {
                "/tmp/waypad-readme-dark.png".to_string()
            } else {
                "/tmp/waypad-readme.png".to_string()
            };
            let mut f = std::fs::File::create(path).unwrap();
            surf.write_to_png(&mut f).unwrap();
        }
    }

    #[test]
    fn sidebar_lists_expands_and_sorts() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-sidebar-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(dir.join("b_dir")).unwrap();
        std::fs::write(dir.join("b_dir").join("nested.txt"), "n").unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("c.md"), "# c").unwrap();
        let mut sb = Sidebar::new(dir.clone());
        let names = |sb: &Sidebar| {
            sb.rows
                .iter()
                .map(|r| (r.name.clone(), r.depth))
                .collect::<Vec<_>>()
        };
        // Root expanded: directories first, then files, no nesting yet.
        assert_eq!(
            names(&sb),
            vec![
                ("b_dir".to_string(), 0),
                ("a.txt".to_string(), 0),
                ("c.md".to_string(), 0)
            ]
        );
        // Expanding lists children one level deeper; collapsing hides them.
        sb.toggle(&dir.join("b_dir"));
        assert_eq!(
            names(&sb),
            vec![
                ("b_dir".to_string(), 0),
                ("nested.txt".to_string(), 1),
                ("a.txt".to_string(), 0),
                ("c.md".to_string(), 0)
            ]
        );
        sb.toggle(&dir.join("b_dir"));
        assert_eq!(sb.rows.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_folder_toggles_within_the_session() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-folder-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        let store = temp_store("folder");
        let mut app = App::new(store.clone(), false, true, &[]);
        assert!(app.sidebar.is_none());
        // Folder picker completion installs the sidebar.
        app.complete_file_choice(dir.clone(), FileMode::OpenFolder, None, false);
        assert_eq!(
            app.sidebar.as_ref().unwrap().root,
            dir,
            "sidebar rooted at the chosen folder"
        );
        // Toggling hides it, but the folder stays remembered;
        // toggling again shows the same tree.
        app.exec_action(Action::ToggleSidebar);
        assert!(!app.sidebar.as_ref().unwrap().visible, "hidden");
        app.exec_action(Action::ToggleSidebar);
        assert!(app.sidebar.as_ref().unwrap().visible, "shown again");
        // With nothing open, Show Sidebar asks for a folder instead
        // of doing nothing.
        app.sidebar = None;
        app.exec_action(Action::ToggleSidebar);
        assert!(matches!(app.dialog, Some(Dialog::FilePicker { .. })));
        // A fresh instance starts with no folder.
        app.shutdown();
        drop(app);
        let app2 = App::new(store, true, true, &[]);
        assert!(app2.sidebar.is_none(), "no folder restored");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opened_folder_restores_across_launch() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-folderrestore-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        std::fs::write(dir.join("sub").join("g.txt"), "y").unwrap();
        let store = temp_store("folderrestore");
        {
            let mut app = App::new(store.clone(), false, true, &[]);
            app.complete_file_choice(dir.clone(), FileMode::OpenFolder, None, false);
            let sb = app.sidebar.as_mut().unwrap();
            sb.toggle(&dir.join("sub"));
            sb.width = 300.0;
            sb.scroll = 20.0;
            app.shutdown();
        }
        // Relaunch: folder, expansion, width, scroll and visibility
        // all come back.
        let mut app = App::new(store.clone(), true, true, &[]);
        let sb = app.sidebar.as_ref().expect("folder restored");
        assert_eq!(sb.root, dir);
        assert_eq!(sb.width, 300.0);
        assert_eq!(sb.scroll, 20.0);
        assert!(sb.visible);
        assert!(sb.expanded.contains(&dir.join("sub")), "expansion kept");
        assert!(
            sb.rows
                .iter()
                .any(|r| r.path == dir.join("sub").join("g.txt")),
            "expanded rows rebuilt"
        );
        // Hidden state persists too.
        app.exec_action(Action::ToggleSidebar);
        app.shutdown();
        drop(app);
        let app = App::new(store.clone(), true, true, &[]);
        assert!(!app.sidebar.as_ref().expect("folder kept").visible);
        drop(app);
        // A root that no longer exists restores as no sidebar.
        std::fs::remove_dir_all(&dir).unwrap();
        let app = App::new(store, true, true, &[]);
        assert!(app.sidebar.is_none());
    }

    #[test]
    fn sidebar_font_size_actions_clamp_reset_and_draw() {
        let store = temp_store("sbfont");
        let mut app = App::new(store, false, true, &[]);
        assert_eq!(app.settings.sidebar_font_size, 12.0);
        for _ in 0..30 {
            app.exec_action(Action::SidebarFontIn);
        }
        assert_eq!(app.settings.sidebar_font_size, 24.0);
        for _ in 0..30 {
            app.exec_action(Action::SidebarFontOut);
        }
        assert_eq!(app.settings.sidebar_font_size, 8.0);
        app.exec_action(Action::SidebarFontIn);
        app.exec_action(Action::SidebarFontReset);
        assert_eq!(app.settings.sidebar_font_size, 12.0);
        // Editor zoom is independent.
        assert_eq!(app.settings.font_size, 13.0);
        // Menu paths resolve.
        let path = |a: &str, b: &str| vec![a.to_string(), b.to_string()];
        assert!(matches!(
            menu_action(&path("View", "Increase Sidebar Font")),
            Some(Action::SidebarFontIn)
        ));
        assert!(matches!(
            menu_action(&path("View", "Decrease Sidebar Font")),
            Some(Action::SidebarFontOut)
        ));
        // Drawing at the maximum size (scaled header/rows) works.
        app.settings.sidebar_font_size = 24.0;
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../waypad-core/src");
        app.sidebar = Some(Sidebar::new(root));
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 900.0, 600.0);
    }

    #[test]
    fn sidebar_draws_offscreen() {
        let store = temp_store("sbshot");
        let mut app = App::new(store, false, true, &[]);
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../waypad-core/src");
        app.sidebar = Some(Sidebar::new(root));
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        // A click on a directory row toggles expansion (row 0 is the
        // first entry; its rect is at the top of the list).
        let before = app.sidebar.as_ref().unwrap().rows.len();
        let first_dir = app
            .sidebar
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .position(|r| r.is_dir);
        if let Some(i) = first_dir {
            let y = 24.0 + app.panes[0].rect.y + i as f64 * 20.0 + 10.0;
            app.ui.on_press(60.0, y);
            {
                let ctx = cairo::Context::new(&surf).unwrap();
                app.draw_frame(&ctx, 900.0, 600.0);
            }
            assert_ne!(
                app.sidebar.as_ref().unwrap().rows.len(),
                before,
                "clicking a dir row expands it"
            );
        }
        // A preview (transient) tab renders its title in italic.
        let first_file = app
            .sidebar
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .find(|r| !r.is_dir)
            .map(|r| r.path.clone());
        if let Some(f) = first_file {
            app.open_path_as(&f, true);
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
            let mut out = std::fs::File::create("/tmp/waypad-sidebar-preview.png").unwrap();
            surf.write_to_png(&mut out).unwrap();
            // Double-clicking the same row pins the preview tab.
            let row = app
                .sidebar
                .as_ref()
                .unwrap()
                .rows
                .iter()
                .position(|r| !r.is_dir)
                .unwrap();
            let y = app.panes[0].rect.y + 24.0 + row as f64 * 20.0 + 10.0;
            app.press_double = true;
            app.ui.on_press(60.0, y);
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
            let tab = app.panes[0]
                .tabs
                .iter()
                .find(|t| t.doc(&app.docs).path.as_deref() == Some(f.as_path()))
                .unwrap();
            assert!(!tab.transient, "double-click pins the preview tab");
        }
        let mut f = std::fs::File::create("/tmp/waypad-sidebar.png").unwrap();
        surf.write_to_png(&mut f).unwrap();
    }

    #[test]
    fn sidebar_collapse_click_does_not_panic() {
        // Regression: toggling a dir row used to mutate the row list
        // while the draw loop was still indexing it (index out of
        // bounds on the next iteration).
        let dir = std::env::temp_dir().join(format!(
            "waypad-sbcollapse-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(dir.join("many")).unwrap();
        for i in 0..30 {
            std::fs::write(dir.join("many").join(format!("f{i}.txt")), "x").unwrap();
        }
        let store = temp_store("sbcollapse");
        let mut app = App::new(store, false, true, &[]);
        let mut sb = Sidebar::new(dir.clone());
        sb.toggle(&dir.join("many")); // expanded: 32 rows
        assert!(sb.rows.len() > 30);
        app.sidebar = Some(sb);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        // Click the "many" dir row (row 0 of the list): collapses it.
        let y = app.panes[0].rect.y + 24.0 + 10.0;
        app.ui.on_press(60.0, y);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        assert_eq!(app.sidebar.as_ref().unwrap().rows.len(), 1, "collapsed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidebar_edge_drag_resizes_width() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-sbresize-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        let store = temp_store("sbresize");
        let mut app = App::new(store, false, true, &[]);
        app.sidebar = Some(Sidebar::new(dir.clone()));
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 900.0, 600.0);
        let sr = app.sidebar_rect.expect("sidebar drawn");
        let mid_y = sr.y + 100.0;
        assert!(app.sidebar_edge_at(sr.right(), mid_y), "edge hit test");
        assert!(!app.sidebar_edge_at(sr.right() - 30.0, mid_y));
        // Press on the band, drag right: width follows the pointer.
        app.left_down = true;
        app.ui.on_press(sr.right(), mid_y);
        app.draw_frame(&ctx, 900.0, 600.0);
        assert!(app.sidebar_dragging, "press on the edge starts a drag");
        app.ui.on_move(300.0, mid_y);
        app.draw_frame(&ctx, 900.0, 600.0);
        assert_eq!(app.sidebar.as_ref().unwrap().width, 300.0);
        // Clamped at the minimum.
        app.ui.on_move(50.0, mid_y);
        app.draw_frame(&ctx, 900.0, 600.0);
        assert_eq!(app.sidebar.as_ref().unwrap().width, 120.0);
        // Release ends the drag.
        app.left_down = false;
        app.ui.on_release(50.0, mid_y);
        app.draw_frame(&ctx, 900.0, 600.0);
        assert!(!app.sidebar_dragging, "release ends the drag");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_menu_shields_sidebar_rows() {
        // Regression: the sidebar was drawn before the menu bar
        // pre-blocked its dropdown, so clicking a menu item also
        // clicked the file-list row underneath.
        let dir = std::env::temp_dir().join(format!(
            "waypad-sbmenu-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        for i in 0..5 {
            std::fs::write(dir.join("inner").join(format!("f{i}.txt")), "x").unwrap();
        }
        let store = temp_store("sbmenu");
        let mut app = App::new(store, false, true, &[]);
        app.sidebar = Some(Sidebar::new(dir.clone()));
        let rows = app.sidebar.as_ref().unwrap().rows.len();
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        app.ui.open_menu = Some("File".to_string());
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        // A point inside the open File dropdown that is also over the
        // first sidebar row (the "inner" dir).
        app.ui.on_press(60.0, 100.0);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        assert_eq!(
            app.sidebar.as_ref().unwrap().rows.len(),
            rows,
            "the dropdown press must not expand the row underneath"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore]
    fn open_folder_perf() {
        let store = temp_store("ofperf");
        let mut app = App::new(store, false, true, &[]);
        let dir = std::env::temp_dir().join("waypad-ofperf");
        std::fs::create_dir_all(dir.join("big")).unwrap();
        for i in 0..3000 {
            std::fs::write(dir.join("big").join(format!("f{i}.txt")), "x").unwrap();
        }
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 2200, 1520).unwrap();
        let t = std::time::Instant::now();
        app.complete_file_choice(dir.clone(), FileMode::OpenFolder, None, false);
        let accept = t.elapsed();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 1100.0, 760.0);
        }
        let frame = t.elapsed() - accept;
        // Expand the 3000-entry dir: the slowest realistic case.
        let sb = app.sidebar.as_mut().unwrap();
        let t2 = std::time::Instant::now();
        sb.toggle(&dir.join("big"));
        let expand = t2.elapsed();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 1100.0, 760.0);
        }
        let frame2 = t2.elapsed() - expand;
        eprintln!("accept {accept:?} frame {frame:?} expand3000 {expand:?} frame-after {frame2:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidebar_preview_tabs_are_reused_and_pinned() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-preview-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.join(f), f).unwrap();
        }
        let store = temp_store("preview");
        let mut app = App::new(store, false, true, &[]);
        let tabs = |app: &App| app.panes[0].tabs.len();
        let start = tabs(&app);
        // Single (transient) opens reuse one tab (and the first open
        // replaces the pristine untitled placeholder).
        app.open_path_as(&dir.join("a.txt"), true);
        assert_eq!(tabs(&app), start);
        assert!(app.panes[0].tabs[app.panes[0].active].transient);
        app.open_path_as(&dir.join("b.txt"), true);
        assert_eq!(tabs(&app), start, "preview tab reused, not stacked");
        assert_eq!(
            app.active_doc().unwrap().path.as_deref(),
            Some(dir.join("b.txt").as_path())
        );
        // A permanent open of the same file pins it.
        app.open_path_as(&dir.join("b.txt"), false);
        assert!(!app.panes[0].tabs[app.panes[0].active].transient);
        app.open_path_as(&dir.join("a.txt"), true);
        assert_eq!(tabs(&app), start + 1, "pinned tab is not reused");
        // A dirty preview is never discarded by the next one.
        app.active_doc_mut().unwrap().insert("edit");
        app.open_path_as(&dir.join("c.txt"), true);
        assert_eq!(tabs(&app), start + 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opening_a_file_replaces_a_pristine_untitled_tab() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-replace-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.join(f), f).unwrap();
        }
        let store = temp_store("replace");
        let mut app = App::new(store, false, true, &[]);
        // The startup buffer is empty and untitled: replaced.
        assert_eq!(app.panes[0].tabs.len(), 1);
        app.open_path_as(&dir.join("a.txt"), true);
        assert_eq!(app.panes[0].tabs.len(), 1, "placeholder replaced");
        assert_eq!(
            app.active_doc().unwrap().path.as_deref(),
            Some(dir.join("a.txt").as_path())
        );
        // A dirty untitled tab survives the next open.
        app.new_tab_in(0);
        app.active_doc_mut().unwrap().insert("draft");
        app.open_path_as(&dir.join("b.txt"), true);
        let has_draft = |app: &App| {
            app.panes[0]
                .tabs
                .iter()
                .any(|t| t.doc(&app.docs).path.is_none() && t.doc(&app.docs).text() == "draft")
        };
        assert!(
            has_draft(&app),
            "dirty draft kept (the a.txt preview is reused)"
        );
        // ...and an empty untitled tab does not survive.
        app.new_tab_in(0);
        app.open_path_as(&dir.join("c.txt"), true);
        assert!(has_draft(&app));
        // A Ctrl+N buffer is the user's, even when empty: kept, and
        // shown in the strip (not a placeholder).
        let untitled_empty = app.panes[0]
            .tabs
            .iter()
            .filter(|t| {
                let d = t.doc(&app.docs);
                d.path.is_none() && d.text().is_empty()
            })
            .count();
        assert_eq!(untitled_empty, 1, "Ctrl+N empty tab kept");
        assert!(app.panes[0]
            .tabs
            .iter()
            .filter(|t| {
                let d = t.doc(&app.docs);
                d.path.is_none() && d.text().is_empty()
            })
            .all(|t| !t.placeholder));
        assert!(
            app.panes[0].tabs.iter().all(|t| !t.placeholder),
            "no placeholder left"
        );
        assert!(app.panes[0]
            .tabs
            .iter()
            .any(|t| t.doc(&app.docs).path.as_deref() == Some(dir.join("c.txt").as_path())));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn double_click_tab_header_pins_preview() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-tabpin-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        let store = temp_store("tabpin");
        let mut app = App::new(store, false, true, &[]);
        app.open_path_as(&dir.join("a.txt"), true);
        assert!(app.panes[0].tabs[0].transient);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        let strip = app.panes[0].strip_rect;
        app.press_double = true;
        app.ui.on_press(strip.x + 40.0, strip.y + strip.h / 2.0);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        assert!(!app.panes[0].tabs[0].transient, "double-click pins the tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_untitled_tab_is_hidden_from_the_strip() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-hide-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        let store = temp_store("hide");
        let mut app = App::new(store, false, true, &[]);
        app.open_path(&dir.join("a.txt"));
        app.new_placeholder_in(0); // implicit empty buffer, active
        assert_eq!(app.panes[0].active, 1);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        // The hidden placeholder takes no strip space: a press at the
        // first tab position hits the file tab, not the placeholder.
        let strip = app.panes[0].strip_rect;
        app.ui.on_press(strip.x + 40.0, strip.y + strip.h / 2.0);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        }
        assert_eq!(app.panes[0].active, 0, "first drawn tab is the file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tab_reorder_index() {
        let lefts = [10.0, 110.0, 210.0];
        let widths = [100.0, 100.0, 100.0];
        assert_eq!(tab_index_at(&lefts, &widths, 5.0), 0);
        assert_eq!(tab_index_at(&lefts, &widths, 59.0), 0);
        assert_eq!(tab_index_at(&lefts, &widths, 61.0), 1);
        assert_eq!(tab_index_at(&lefts, &widths, 999.0), 2);
        assert_eq!(tab_index_at(&[], &[], 5.0), 0);
    }

    #[test]
    fn closing_a_tab_left_of_the_active_one_keeps_it_active() {
        let store = temp_store("closeactive");
        let mut app = App::new(store, false, true, &[]);
        app.new_tab_in(0);
        app.new_tab_in(0);
        app.new_tab_in(0);
        app.panes[0].active = 2;
        let shown = app.panes[0].tabs[2].doc_id;
        app.close_tab_now(0, 0);
        assert_eq!(app.panes[0].active, 1, "active index follows its tab");
        assert_eq!(app.panes[0].tabs[1].doc_id, shown, "same tab still shown");
    }

    #[test]
    fn submenu_entries_map_to_actions() {
        let path = |a: &str, b: &str, c: &str| vec![a.to_string(), b.to_string(), c.to_string()];
        assert!(matches!(
            menu_action(&path("Edit", "EOL Conversion", "Windows (CRLF)")),
            Some(Action::SetLineEnding(LineEnding::Crlf))
        ));
        assert!(matches!(
            menu_action(&path("Edit", "EOL Conversion", "Macintosh (CR)")),
            Some(Action::SetLineEnding(LineEnding::Cr))
        ));
        assert!(matches!(
            menu_action(&path("View", "Tab Width", "8")),
            Some(Action::SetTabWidth(8))
        ));
    }

    #[test]
    fn reorder_tab_action() {
        let store = temp_store("reorder");
        let mut app = App::new(store, false, true, &[]);
        app.new_tab_in(0);
        app.panes[0].tabs[0].doc_mut(&mut app.docs).insert("A");
        app.panes[0].tabs[1].doc_mut(&mut app.docs).insert("B");
        app.exec_action(Action::ReorderTab(0, 1, 0));
        assert_eq!(app.panes[0].tabs[0].doc(&app.docs).text(), "B");
        assert_eq!(app.panes[0].tabs[1].doc(&app.docs).text(), "A");
        assert_eq!(app.panes[0].active, 0);
    }

    #[test]
    fn readonly_large_survives_restart() {
        let store = temp_store("rolarge");
        let mut app = App::new(store.clone(), false, true, &[]);
        app.active_doc_mut().unwrap().readonly = true;
        app.shutdown();
        drop(app); // release the session lock like process exit
        let app2 = App::new(store, true, true, &[]);
        assert!(app2.active_doc().unwrap().readonly);
        // Read-only tabs always run in large-file mode.
        assert!(app2.panes[0].tabs[0].large);
    }

    #[test]
    fn crash_recovery_restores_edits_caret_scroll_and_tab_order() {
        // Simulate a crash: autosave (the periodic tick path) writes
        // backups + session, then the app is dropped WITHOUT
        // shutdown() — no cleanup runs, like kill -9.
        let store = temp_store("crash");
        let dir = std::env::temp_dir().join(format!("waypad-crash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("data.txt");
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        let (texts, carets, scrolls, active);
        {
            let mut app = App::new(store.clone(), false, true, &[]);
            // Tab 0: the initial untitled buffer, with unsaved text.
            app.active_doc_mut().unwrap().insert("unsaved draft\n");
            // Tab 1: a file, edited but not saved.
            app.open_path(&file);
            {
                let doc = app.active_doc_mut().unwrap();
                doc.caret = Pos::new(2, 3);
                doc.insert("X");
                doc.anchor = Some(Pos::new(1, 1));
            }
            // Tab 2: another untitled buffer.
            app.new_tab_in(0);
            app.active_doc_mut().unwrap().insert("second draft");
            app.panes[0].active = 1;
            app.panes[0].tabs[1].scroll = 42.5;
            app.panes[0].tabs[1].scroll_x = 7.0;
            app.panes[0].tabs[2].scroll = 3.0;
            texts = app.panes[0]
                .tabs
                .iter()
                .map(|t| t.doc(&app.docs).text())
                .collect::<Vec<_>>();
            carets = app.panes[0]
                .tabs
                .iter()
                .map(|t| {
                    (
                        t.doc(&app.docs).caret,
                        t.doc(&app.docs).anchor,
                        t.doc(&app.docs).dirty,
                    )
                })
                .collect::<Vec<_>>();
            scrolls = app.panes[0]
                .tabs
                .iter()
                .map(|t| (t.scroll, t.scroll_x))
                .collect::<Vec<_>>();
            active = app.panes[0].active;
            app.autosave();
            // No shutdown(): drop only.
        }
        // The file on disk was never saved over.
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\nthree\n");
        let app2 = App::new(store, true, true, &[]);
        let pane = &app2.panes[0];
        assert_eq!(pane.tabs.len(), texts.len(), "tab count survives");
        for (i, tab) in pane.tabs.iter().enumerate() {
            assert_eq!(
                tab.doc(&app2.docs).text(),
                texts[i],
                "tab {i} text (unsaved edits)"
            );
            assert_eq!(tab.doc(&app2.docs).caret, carets[i].0, "tab {i} caret");
            assert_eq!(tab.doc(&app2.docs).anchor, carets[i].1, "tab {i} anchor");
            assert_eq!(tab.doc(&app2.docs).dirty, carets[i].2, "tab {i} dirty flag");
            assert_eq!((tab.scroll, tab.scroll_x), scrolls[i], "tab {i} scroll");
        }
        assert_eq!(pane.active, active, "active tab survives");
        assert_eq!(
            pane.tabs[1].doc(&app2.docs).path.as_deref(),
            Some(file.as_path()),
            "tab order preserved"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_tab_renders_and_clamps_against_mapped_file() {
        let dir = std::env::temp_dir().join(format!("waypad-pv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.log");
        let text: String = (0..2000).map(|i| format!("log line {i}\n")).collect();
        std::fs::write(&path, text).unwrap();
        let store = temp_store("pv");
        let mut app = App::new(store, false, true, &[]);
        {
            let tab = &mut app.panes[0].tabs[0];
            tab.doc_mut(&mut app.docs).readonly = true;
            tab.large = true;
            tab.preview = Some(waypad_core::LineView::open(&path, 1).unwrap());
            tab.scroll = 1e9; // far past the truncated document
        }
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 500).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 500.0);
        }
        let tab = &app.panes[0].tabs[0];
        assert!(
            tab.line_h > 0.0 && tab.view_h > 0.0,
            "geometry cached for key scrolling"
        );
        let max =
            (tab.preview.as_ref().unwrap().line_count() as f64 * tab.line_h - tab.view_h).max(0.0);
        // Clamped against the mapped file (2001 lines), not the Document.
        assert!(
            (tab.scroll - max).abs() < 0.01,
            "scroll {} vs max {}",
            tab.scroll,
            max
        );
        assert!(max > 2000.0 * tab.line_h - tab.view_h - 0.01);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Split, then mirror pane 0's tab into pane 1; returns the
    /// clone tab's index in pane 1 and the shared DocId.
    fn make_mirror(app: &mut App) -> (usize, DocId) {
        app.split_pane(SplitDir::Row);
        app.active_pane = 0;
        let src_id = app.panes[0].tabs[0].doc_id;
        app.exec_action(Action::MirrorToOtherView);
        let clone_idx = app.panes[1]
            .tabs
            .iter()
            .position(|t| t.doc_id == src_id)
            .expect("mirror creates a shared tab in the other pane");
        (clone_idx, src_id)
    }

    #[test]
    fn mirror_to_other_view_makes_an_editable_shared_tab() {
        let store = temp_store("mirroredit");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut()
            .unwrap()
            .insert("line one\nline two\nline three\nline four\n");
        let (clone_idx, src_id) = make_mirror(&mut app);
        assert_eq!(app.docs.refs(src_id), 2, "clone holds a second reference");
        assert_eq!(app.panes[1].active, clone_idx);
        // Type through the clone view (the normal editor key path):
        // the source view's document changes immediately.
        app.active_pane = 1;
        use xkbcommon::xkb::keysyms::KEY_x;
        let effect = {
            let doc = app.tab_doc_mut(1, clone_idx).unwrap();
            crate::editor::handle_key(doc, KEY_x, false, false, false, "X", 4)
        };
        assert_eq!(effect, crate::editor::EditEffect::Handled);
        assert!(app.tab_doc(0, 0).unwrap().text().ends_with('X'));
        assert_eq!(
            app.tab_doc(0, 0).unwrap().text(),
            app.tab_doc(1, clone_idx).unwrap().text()
        );
        // Toggling from the source pane removes only the clone view.
        app.active_pane = 0;
        app.exec_action(Action::MirrorToOtherView);
        assert_eq!(app.docs.refs(src_id), 1);
        assert!(
            app.panes[1].tabs.iter().all(|t| t.doc_id != src_id),
            "clone view gone from pane 1"
        );
        assert!(app.tab_doc(0, 0).unwrap().text().ends_with('X'));
    }

    #[test]
    fn closing_a_mirror_view_keeps_the_dirty_document() {
        let store = temp_store("mirrorclose");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("unsaved work\n");
        let (clone_idx, src_id) = make_mirror(&mut app);
        assert!(app.tab_doc(0, 0).unwrap().dirty);
        // Closing the clone view is not closing the document: no
        // save prompt, and the source tab keeps the dirty text.
        app.request_close_tab(1, clone_idx);
        assert!(app.dialog.is_none(), "no save prompt for a view-only close");
        assert!(app.panes[1].tabs.iter().all(|t| t.doc_id != src_id));
        assert_eq!(app.tab_doc(0, 0).unwrap().text(), "unsaved work\n");
        assert!(app.docs.get(src_id).is_some());
    }

    #[test]
    fn mirrored_tabs_restore_as_one_shared_document() {
        let store = temp_store("mirrorrestore");
        let mut app = App::new(store.clone(), false, true, &[]);
        app.active_doc_mut().unwrap().insert("shared text\nmore\n");
        let (clone_idx, _) = make_mirror(&mut app);
        app.panes[1].tabs[clone_idx].scroll = 42.0;
        let state = WindowState::from_session("win-mirror", &app.session_snapshot());
        drop(app);
        store.save_window_state(&state).unwrap();
        let app = App::new_for_window(store, "win-mirror", true, &[]);
        assert_eq!(app.panes.len(), 2);
        let src = app.panes[0].tabs[0].doc_id;
        let clone = app.panes[1]
            .tabs
            .iter()
            .find(|t| t.doc_id == src)
            .expect("restored clone view shares the source document");
        assert_eq!(app.docs.refs(src), 2);
        assert_eq!(src, clone.doc_id);
        assert_eq!(
            clone.scroll, 42.0,
            "per-view scroll survives the round trip"
        );
        assert_eq!(
            app.tab_doc(0, 0).unwrap().text(),
            app.tab_doc(
                1,
                app.panes[1]
                    .tabs
                    .iter()
                    .position(|t| t.doc_id == src)
                    .unwrap()
            )
            .unwrap()
            .text()
        );
    }

    #[test]
    fn mapped_journal_backup_restores_over_the_file() {
        // A mapped document's backup is a piece journal, not text:
        // session restore replays it over the on-disk file.
        let dir = std::env::temp_dir().join(format!(
            "waypad-journalrestore-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let mut doc = Document::open_mapped("buf-journal1", &path).unwrap();
        doc.set_caret(Pos::new(1, 0), false);
        doc.insert("inserted\n");
        let edited = doc.text();
        let store = temp_store("journalrestore");
        let name = store
            .write_backup_with("buf-journal1", |f| doc.write_journal_to(f))
            .unwrap();
        let mut state = WindowState::new("win-journal");
        state.panes[0].tabs.push(TabSession {
            id: "buf-journal1".into(),
            path: Some(path.to_string_lossy().into_owned()),
            backup: Some(name),
            dirty: true,
            ..TabSession::default()
        });
        store.save_window_state(&state).unwrap();
        let app = App::new_for_window(store, "win-journal", true, &[]);
        let doc = app.active_doc().unwrap();
        assert!(doc.mapped, "journal restore stays in mapped mode");
        assert!(doc.dirty);
        assert_eq!(doc.text(), edited);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clicking_the_mirror_moves_the_shared_caret() {
        let store = temp_store("mirrorclick");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut()
            .unwrap()
            .insert("line one\nline two\nline three\nline four\n");
        let (clone_idx, _) = make_mirror(&mut app);
        app.active_pane = 1;
        app.panes[1].active = clone_idx;
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 500).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 500.0);
        }
        let rect = app.panes[1].editor_rect;
        // Click in the mirror, on its third visible line.
        let ctx = cairo::Context::new(&surf).unwrap();
        let mut st = crate::ui::UiState::new();
        let line_h = {
            let ui = crate::ui::Ui::new(&ctx, &mut st);
            crate::editor::metrics(
                &ui,
                app.panes[0].tabs[0].doc(&app.docs),
                rect,
                &crate::editor::EditorStyle::default(),
            )
            .line_h
        };
        let (cx, cy) = (rect.x + 40.0, rect.y + line_h * 2.5);
        app.ui.on_press(cx, cy);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 500.0);
        }
        // The click landed on line 2 of the shared document.
        assert_eq!(app.panes[0].tabs[0].doc(&app.docs).caret.line, 2);
        assert!(app.panes[0].tabs[0].doc(&app.docs).caret.col <= 4);
    }

    #[test]
    fn bulk_close_keeps_one_tab() {
        let store = temp_store("close");
        let mut app = App::new(store, false, true, &[]);
        app.new_tab_in(0);
        app.new_tab_in(0);
        assert_eq!(app.panes[0].tabs.len(), 3);
        app.close_targets(Some((0, 1)));
        assert_eq!(app.panes[0].tabs.len(), 1);
        // Closing everything leaves one pane with a fresh buffer.
        app.close_targets(None);
        assert_eq!(app.panes.len(), 1);
        assert_eq!(app.panes[0].tabs.len(), 1);
    }

    #[test]
    fn slot_window_restores_size_and_adopts_its_session_id() {
        // Slot window: size/maximized/session id come from its slot.
        let store = temp_store("slotsession");
        let mut state = WindowState::new("win-pos");
        state.window.width = 800;
        state.window.height = 600;
        state.window.maximized = true;
        state.window.session_id = Some("sid-slot".into());
        store.save_window_state(&state).unwrap();
        let app = App::new_for_window(store.clone(), "win-pos", true, &[]);
        assert_eq!(app.normal_size, (800, 600));
        assert!(app.maximize_pending);
        assert_eq!(app.session_id.as_deref(), Some("sid-slot"));
        assert!(
            app.may_adopt_session(),
            "a slot window passes its own saved session id"
        );
        drop(app);
        // Primary window adopts too (flock holder)...
        let primary = App::new(store.clone(), true, true, &[]);
        assert!(primary.may_adopt_session());
        // ...but an ephemeral second CLI instance (same store, lock
        // held by the primary) never does: its snapshot merely copies
        // the primary's id, and passing an in-use id is an error.
        let ephemeral = App::new(store, true, true, &[]);
        assert!(ephemeral.window_id.is_none());
        assert!(!ephemeral.may_adopt_session());
    }

    #[test]
    fn closing_a_slot_window_discards_its_state() {
        let store = temp_store("closeslot");
        {
            let mut primary = App::new(store.clone(), true, true, &[]);
            primary.shutdown();
        }
        let mut state = WindowState::new("win-test1");
        state.panes[0].tabs.push(TabSession {
            id: "buf-slot1".into(),
            title: "slot".into(),
            ..TabSession::default()
        });
        store.save_window_state(&state).unwrap();
        // Edited and exited normally: slot + backup exist.
        {
            let mut app = App::new_for_window(store.clone(), "win-test1", true, &[]);
            app.active_doc_mut().unwrap().insert("hello slot");
            app.shutdown();
        }
        assert!(store.load_window_state("win-test1").is_some());
        assert!(store.read_backup(&Store::backup_name("buf-slot1")).is_ok());
        // Closed individually while a sibling (the primary) is still
        // running: slot and backup are discarded. (The sibling is
        // simulated with this process's pid in the registry.)
        store.write_window_pid("main", std::process::id()).unwrap();
        {
            let mut app = App::new_for_window(store.clone(), "win-test1", true, &[]);
            app.request_close_window();
            // Dirty buffer + sibling running: closing asks first.
            assert!(
                matches!(app.dialog, Some(Dialog::ConfirmCloseWindow { count: 1 })),
                "close with unsaved changes prompts"
            );
            app.discard_close_window();
            app.shutdown();
        }
        assert!(
            store.load_window_state("win-test1").is_none(),
            "closed slot must not be restored"
        );
        assert!(
            store.read_backup(&Store::backup_name("buf-slot1")).is_err(),
            "closed window's backup must not resurface as an orphan tab"
        );
        // The primary (still Exit-preserved) does not queue it.
        let primary = App::new(store, true, true, &[]);
        assert!(primary.pending_window_spawns.is_empty());
    }

    #[test]
    fn closing_primary_with_sibling_running_discards_session() {
        // Plain primary: with a sibling still running, close
        // discards session.json and backups.
        let store = temp_store("closeprimary");
        {
            let mut app = App::new(store.clone(), true, true, &[]);
            app.active_doc_mut().unwrap().insert("unsaved primary");
            app.shutdown();
        }
        assert!(store.load_session().is_some());
        assert_eq!(store.list_backups().unwrap().len(), 1);
        store
            .write_window_pid("win-other", std::process::id())
            .unwrap();
        {
            let mut app = App::new(store.clone(), true, true, &[]);
            app.request_close_window();
            assert!(
                matches!(app.dialog, Some(Dialog::ConfirmCloseWindow { count: 1 })),
                "close with unsaved changes prompts"
            );
            app.discard_close_window();
            app.shutdown();
        }
        assert!(store.load_session().is_none(), "session discarded");
        assert!(store.list_backups().unwrap().is_empty());
        let app = App::new(store, true, true, &[]);
        assert_eq!(app.active_doc().unwrap().text(), "", "fresh window");
        drop(app);

        // Adopted slot (no session.json): closing the adopting
        // primary must not leave the slot behind to be re-adopted.
        let store = temp_store("closeadopt");
        let mut state = WindowState::new("win-adopt");
        state.panes[0].tabs.push(TabSession {
            id: "buf-adopt".into(),
            title: "adopted".into(),
            ..TabSession::default()
        });
        store.save_window_state(&state).unwrap();
        store
            .write_window_pid("win-other", std::process::id())
            .unwrap();
        {
            let mut app = App::new(store.clone(), true, true, &[]);
            assert_eq!(app.adopted_slot.as_deref(), Some("win-adopt"));
            app.request_close_window();
            app.shutdown();
        }
        assert!(store.load_window_state("win-adopt").is_none());
        assert!(store.load_session().is_none());
        let app = App::new(store, true, true, &[]);
        assert!(app.pending_window_spawns.is_empty());
        assert_eq!(app.active_doc().unwrap().text(), "");
    }

    #[test]
    fn closing_the_only_window_preserves_its_state() {
        // Only one window running: closing it any way saves like
        // Exit, so the next launch restores everything.
        let store = temp_store("onlyprimary");
        {
            let mut app = App::new(store.clone(), true, true, &[]);
            app.active_doc_mut().unwrap().insert("keep me");
            app.shutdown();
        }
        {
            let mut app = App::new(store.clone(), true, true, &[]);
            app.request_close_window();
            app.shutdown();
        }
        assert!(store.load_session().is_some(), "session preserved");
        assert_eq!(store.list_backups().unwrap().len(), 1);
        let app = App::new(store.clone(), true, true, &[]);
        assert_eq!(app.active_doc().unwrap().text(), "keep me");
        drop(app);

        // Only a slot window running: its slot is preserved and a
        // relaunch adopts it with its edits.
        let store = temp_store("onlyslot");
        let mut state = WindowState::new("win-only");
        state.panes[0].tabs.push(TabSession {
            id: "buf-only".into(),
            title: "only".into(),
            ..TabSession::default()
        });
        store.save_window_state(&state).unwrap();
        {
            let mut app = App::new_for_window(store.clone(), "win-only", true, &[]);
            app.active_doc_mut().unwrap().insert("keep slot");
            app.shutdown();
        }
        {
            let mut app = App::new_for_window(store.clone(), "win-only", true, &[]);
            app.request_close_window();
            app.shutdown();
        }
        assert!(
            store.load_window_state("win-only").is_some(),
            "slot preserved"
        );
        let app = App::new(store, true, true, &[]);
        assert_eq!(app.active_doc().unwrap().text(), "keep slot");
        drop(app);

        // Adopted slot alone: closing saves it as the primary
        // session (and consumes the slot file).
        let store = temp_store("onlyadopt");
        let mut state = WindowState::new("win-adopt2");
        state.panes[0].tabs.push(TabSession {
            id: "buf-adopt2".into(),
            title: "adopted".into(),
            ..TabSession::default()
        });
        store.save_window_state(&state).unwrap();
        {
            let mut app = App::new(store.clone(), true, true, &[]);
            assert_eq!(app.adopted_slot.as_deref(), Some("win-adopt2"));
            app.request_close_window();
            app.shutdown();
        }
        let session = store.load_session().expect("adopted state saved");
        assert_eq!(session.panes[0].tabs[0].title, "adopted");
        assert!(store.load_window_state("win-adopt2").is_none());
    }

    #[test]
    fn slot_window_roundtrips_and_primary_spawns_it() {
        let store = temp_store("slotwindow");
        // Primary window exists (session.json on disk).
        {
            let mut primary = App::new(store.clone(), true, true, &[]);
            primary.shutdown();
        }
        // An extra window's slot with one untitled tab.
        let mut state = WindowState::new("win-test1");
        state.panes[0].tabs.push(TabSession {
            id: "buf-slot1".into(),
            title: "slot".into(),
            ..TabSession::default()
        });
        store.save_window_state(&state).unwrap();
        // The slot process restores it, edits, and exits cleanly.
        {
            let mut app = App::new_for_window(store.clone(), "win-test1", true, &[]);
            assert_eq!(app.window_id.as_deref(), Some("win-test1"));
            assert_eq!(app.panes[0].tabs.len(), 1);
            app.active_doc_mut().unwrap().insert("hello slot");
            app.shutdown();
        }
        // Its slot file carries the edit (text via the shared backup).
        let saved = store.load_window_state("win-test1").unwrap();
        assert!(saved.panes[0].tabs[0].dirty);
        assert!(saved.panes[0].tabs[0].backup.is_some());
        // Next launch: the primary restores its own window and queues
        // the (not-running) slot for spawning, without folding the
        // slot's tabs into its own panes.
        let primary = App::new(store.clone(), true, true, &[]);
        assert_eq!(primary.pending_window_spawns, vec!["win-test1".to_string()]);
        assert_eq!(primary.active_doc().unwrap().text(), "");
        drop(primary);
        // And the slot window itself restores the edited text.
        let app2 = App::new_for_window(store, "win-test1", true, &[]);
        assert_eq!(app2.active_doc().unwrap().text(), "hello slot");
    }

    #[test]
    fn exit_all_signals_siblings_close_window_does_not() {
        let store = temp_store("quital");
        let mut app = App::new(store.clone(), false, true, &[]);
        store.write_window_pid("main", std::process::id()).unwrap();
        store.write_window_pid("win-dead", 999_999_999).unwrap();
        // Exit: broadcast to siblings (own pid and dead pids are
        // skipped; this test process surviving proves the skip).
        app.request_quit();
        assert!(app.quit_all);
        assert!(!app.running);
        // Close Window: only this window, no broadcast.
        let mut app2 = App::new(store, false, true, &[]);
        app2.request_close_window();
        assert!(!app2.quit_all, "close window must not exit all");
        assert!(!app2.running);
    }

    #[test]
    fn close_window_with_sibling_prompts_and_save_closes() {
        // File-backed dirty tab + sibling running: close asks
        // first; Save writes the file and closes the window.
        let dir = std::env::temp_dir().join(format!(
            "waypad-closewin-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.txt");
        std::fs::write(&path, "orig\n").unwrap();
        let store = temp_store("closewinprompt");
        store
            .write_window_pid("win-other", std::process::id())
            .unwrap();
        let mut app = App::new(store.clone(), true, true, &[]);
        app.open_path(&path);
        app.active_doc_mut().unwrap().insert("edited\n");
        app.request_close_window();
        assert!(
            matches!(app.dialog, Some(Dialog::ConfirmCloseWindow { count: 1 })),
            "prompt before discarding unsaved changes"
        );
        assert!(app.running, "window stays open until answered");
        // Cancel keeps the window open.
        app.dialog = None;
        assert!(app.running);
        app.request_close_window();
        app.save_all_and_close_window();
        assert!(!app.running, "Save & Close closes the window");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edited\norig\n");
        app.shutdown();
        assert!(store.load_session().is_none(), "closed window not restored");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn close_window_save_walks_untitled_through_save_as() {
        // Untitled dirty tab: Save & Close opens Save-As first and
        // resumes the close when the file is chosen.
        let dir = std::env::temp_dir().join(format!(
            "waypad-closewin2-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = temp_store("closewinuntitled");
        store
            .write_window_pid("win-other", std::process::id())
            .unwrap();
        let mut app = App::new(store.clone(), true, true, &[]);
        app.active_doc_mut().unwrap().insert("scratch text");
        app.request_close_window();
        assert!(matches!(
            app.dialog,
            Some(Dialog::ConfirmCloseWindow { .. })
        ));
        app.save_all_and_close_window();
        assert!(app.running, "still open: untitled tab needs a name");
        assert!(
            matches!(app.dialog, Some(Dialog::FilePicker { .. })),
            "Save-As picker opened for the untitled tab"
        );
        let target = dir.join("saved.txt");
        app.complete_file_choice(target.clone(), FileMode::SaveAs, Some((0, 0)), false);
        assert!(!app.running, "close resumes after Save-As completes");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "scratch text");
        app.shutdown();
        assert!(store.load_session().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_instance_does_not_open_folder() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-folder2nd-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = temp_store("folder2nd");
        let mut session = Session::default();
        session.sidebar = Some(SidebarState {
            root: dir.to_string_lossy().into_owned(),
            expanded: vec![dir.to_string_lossy().into_owned()],
            ..SidebarState::default()
        });
        store.save_session(&session).unwrap();
        // Owner (first instance) restores the folder...
        let app1 = App::new(store.clone(), true, true, &[]);
        assert!(app1.session_lock.is_some());
        assert_eq!(app1.sidebar.as_ref().unwrap().root, dir);
        // ...but a second concurrent instance starts with no folder.
        let app2 = App::new(store, true, true, &[]);
        assert!(app2.session_lock.is_none(), "ephemeral second instance");
        assert!(app2.sidebar.is_none(), "2nd instance opens no folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_instance_gets_its_own_store() {
        let store = temp_store("second");
        let app1 = App::new(store.clone(), true, true, &[]);
        let app2 = App::new(store, true, true, &[]);
        assert!(app1.persist_enabled, "first instance persists");
        assert!(app2.persist_enabled, "second instance persists too");
        assert_ne!(
            app1.store.paths().config_dir,
            app2.store.paths().config_dir,
            "second instance must not share the owner's session dir"
        );
        assert!(app2
            .store
            .paths()
            .config_dir
            .to_string_lossy()
            .contains("instances"));
        // The first instance still owns the base lock.
        assert!(app1.session_lock.is_some());
        assert!(app2.session_lock.is_none());
        drop(app1);
        drop(app2);
    }

    #[test]
    fn split_layout_rects_cover_area() {
        let store = temp_store("split");
        let mut app = App::new(store, false, true, &[]);
        app.split_pane(SplitDir::Row);
        let area = Rect::new(0.0, MENU_H, 1000.0, 600.0);
        let mut rects = vec![Rect::default(); app.panes.len()];
        let mut splitters = Vec::new();
        layout_walk(
            &app.layout,
            area,
            &mut rects,
            &mut splitters,
            &mut Vec::new(),
        );
        assert_eq!(splitters.len(), 1);
        assert_eq!(splitters[0].path, Vec::<usize>::new());
        let sum: f64 = rects.iter().map(|r| r.w).sum();
        assert!((sum + SPLIT_GAP - area.w).abs() < 0.01);
        assert!(rects[0].x < rects[1].x);
    }

    #[test]
    fn readonly_preview_rejects_menu_edits() {
        let store = temp_store("roedit");
        let mut app = App::new(store, false, true, &[]);
        {
            let doc = app.active_doc_mut().unwrap();
            doc.insert("hello world");
            doc.dirty = false;
            doc.readonly = true;
            doc.anchor = Some(Pos::new(0, 0));
            doc.caret = Pos::new(0, 5);
        }
        let before = app.active_doc().unwrap().text();
        for a in [
            Action::Cut,
            Action::DuplicateLine,
            Action::DeleteLine,
            Action::InsertDateTime,
            Action::UpperCase,
            Action::LowerCase,
            Action::ToggleComment,
            Action::JoinLines,
            Action::RemoveEmptyLines,
            Action::RemoveDuplicateLines,
            Action::SortAsc,
            Action::IndentToSpaces,
            Action::IndentToTabs,
            Action::TrimWhitespace,
            Action::SetLineEnding(LineEnding::Crlf),
            Action::SetEncoding(waypad_core::Encoding::Utf16Le),
        ] {
            app.exec_action(a);
        }
        let doc = app.active_doc().unwrap();
        assert_eq!(doc.text(), before, "readonly preview must not change");
        assert!(!doc.dirty);
        assert_eq!(doc.line_ending, LineEnding::Lf);
        assert_eq!(doc.encoding, waypad_core::Encoding::Utf8);
    }

    #[test]
    fn menu_undo_redo_cut_schedule_backup() {
        let store = temp_store("menuauto");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("abc");
        app.backup_due = false;
        app.exec_action(Action::Undo);
        assert_eq!(app.active_doc().unwrap().text(), "");
        assert!(
            app.backup_due,
            "menu Undo must schedule a backup/session write"
        );
        app.backup_due = false;
        app.exec_action(Action::Redo);
        assert_eq!(app.active_doc().unwrap().text(), "abc");
        assert!(
            app.backup_due,
            "menu Redo must schedule a backup/session write"
        );
        app.active_doc_mut().unwrap().select_all();
        app.backup_due = false;
        app.exec_action(Action::Cut);
        assert_eq!(app.active_doc().unwrap().text(), "");
        assert!(app.backup_due, "menu Cut must schedule a backup");
    }

    #[test]
    fn keyboard_copy_text_contains_all_selections() {
        let store = temp_store("multicopy");
        let mut app = App::new(store, false, true, &[]);
        {
            let doc = app.active_doc_mut().unwrap();
            doc.insert("foo foo");
            doc.set_caret(Pos::new(0, 1), false);
        }
        app.active_doc_mut().unwrap().add_next_occurrence();
        app.active_doc_mut().unwrap().add_next_occurrence();
        assert_eq!(app.active_doc().unwrap().cursor_count(), 2);
        assert_eq!(app.selected_or_line_text().as_deref(), Some("foo\nfoo"));
        app.active_doc_mut().unwrap().delete_selection();
        assert_eq!(app.active_doc().unwrap().text(), " ");
    }

    #[test]
    fn escape_closes_goto_and_find_on_first_press() {
        let store = temp_store("escdlg");
        let mut app = App::new(store, false, true, &[]);
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        let draw = |app: &mut App| {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        };
        let esc = || crate::ui::KeyEv {
            sym: xkbcommon::xkb::keysyms::KEY_Escape,
            ctrl: false,
            shift: false,
            utf8: String::new(),
        };
        app.exec_action(Action::Goto);
        assert!(matches!(app.dialog, Some(Dialog::GoTo { .. })));
        app.ui.push_key(esc());
        draw(&mut app);
        assert!(app.dialog.is_none(), "Escape closes Go To on first press");
        app.exec_action(Action::Find);
        assert!(app.find.open);
        app.ui.push_key(esc());
        draw(&mut app);
        assert!(!app.find.open, "Escape closes Find on first press");
    }

    #[test]
    fn right_click_editor_activates_that_pane() {
        let store = temp_store("rightpane");
        let mut app = App::new(store, false, true, &[]);
        app.split_pane(SplitDir::Row);
        app.active_pane = 0;
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 500).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 500.0);
        }
        let er = app.panes[1].editor_rect;
        app.ui.on_right_press(er.x + 40.0, er.y + 40.0);
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 500.0);
        }
        assert_eq!(app.active_pane, 1, "right-click targets the clicked pane");
        assert!(app.ctx_menu.is_some());
    }

    #[test]
    fn overlay_press_does_not_touch_pane_or_splitter() {
        let store = temp_store("overlaypress");
        let mut app = App::new(store, false, true, &[]);
        app.split_pane(SplitDir::Row);
        app.active_pane = 0;
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 500).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 500.0);
        }
        let p1 = app.panes[1].rect;
        let sp = app.splitters[0].rect;
        app.dialog = Some(Dialog::Message {
            title: "t".into(),
            text: "x".into(),
        });
        app.on_pointer_press(p1.x + 20.0, p1.y + 20.0, false);
        assert_eq!(app.active_pane, 0);
        app.on_pointer_press(sp.x + sp.w / 2.0, sp.y + sp.h / 2.0, false);
        assert!(app.dragging_split.is_none());
    }

    #[test]
    fn mirror_copies_large_preview_language_and_scroll() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-mirrorflags-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("big.txt");
        std::fs::write(&file, "line1\nline2\n").unwrap();
        let store = temp_store("mirrorflags");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().path = Some(file.clone());
        {
            let tab = &mut app.panes[0].tabs[0];
            tab.large = true;
            tab.lang = Some(crate::syntax::Lang::Rust);
            tab.scroll = 42.0;
            tab.scroll_x = 7.0;
            tab.preview = Some(waypad_core::LineView::open(&file, 1).unwrap());
        }
        app.split_pane(SplitDir::Row);
        app.active_pane = 0;
        app.exec_action(Action::MirrorToOtherView);
        let src_id = app.panes[0].tabs[0].doc_id;
        let clone = app.panes[1]
            .tabs
            .iter()
            .find(|t| t.doc_id == src_id)
            .expect("mirrored tab");
        assert!(clone.large);
        assert!(clone.preview.is_some());
        assert_eq!(clone.lang, Some(crate::syntax::Lang::Rust));
        assert_eq!(clone.scroll, 42.0);
        assert_eq!(clone.scroll_x, 7.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn picker_double_click_directory_swallows_second_press() {
        use waypad_core::filepicker::SortField;
        let (mut app, dir) = picker_test_app("dbldir");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/inside.txt"), "inside").unwrap();
        if let Some(Dialog::FilePicker { picker, .. }) = app.dialog.as_mut() {
            picker.refresh();
            picker.set_sort(SortField::Name);
        }
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 600).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 800.0, 600.0);
        // Row 1 is "sub" with Name sort (".." is row 0).
        app.ui.on_press(PICKER_ROW.0, PICKER_ROW.1);
        app.draw_frame(&ctx, 800.0, 600.0);
        match &app.dialog {
            Some(Dialog::FilePicker { picker, .. }) => {
                assert_eq!(picker.dir, dir.join("sub").canonicalize().unwrap());
            }
            _ => panic!("picker should still be open after navigating"),
        }
        // Second half of the double-click at the same coordinates:
        // row 1 is now inside.txt; it must be ignored, not opened.
        app.press_double = true;
        app.ui.on_press(PICKER_ROW.0, PICKER_ROW.1);
        app.draw_frame(&ctx, 800.0, 600.0);
        assert!(matches!(app.dialog, Some(Dialog::FilePicker { .. })));
        assert_ne!(
            app.active_doc().unwrap().path.as_deref(),
            Some(dir.join("sub/inside.txt").as_path())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dialog_created_during_frame_is_kept() {
        let store = temp_store("midframe");
        store
            .write_window_pid("win-other", std::process::id())
            .unwrap();
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("dirty");
        app.csd_active = true;
        app.last_title = "demo - Waypad".into();
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 700, 420).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        app.draw_frame(&ctx, 700.0, 420.0);
        app.ui.on_press(682.0, 16.0);
        app.draw_frame(&ctx, 700.0, 420.0);
        app.ui.on_release(682.0, 16.0);
        app.draw_frame(&ctx, 700.0, 420.0);
        assert!(
            matches!(app.dialog, Some(Dialog::ConfirmCloseWindow { .. })),
            "mid-frame confirm dialog was overwritten"
        );
    }

    #[test]
    fn quick_open_filters_files_and_enter_opens_selected() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-qo-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("alpha.txt"), "alpha body").unwrap();
        std::fs::write(dir.join("beta.txt"), "beta body").unwrap();
        std::fs::write(dir.join("sub/gamma.txt"), "gamma body").unwrap();
        let store = temp_store("quickopen");
        let mut app = App::new(store, false, true, &[]);
        app.sidebar = Some(Sidebar::new(dir.clone()));
        let menu_path = vec!["Goto".to_string(), "Quick Open...".to_string()];
        assert!(matches!(menu_action(&menu_path), Some(Action::QuickOpen)));
        app.exec_action(Action::QuickOpen);
        assert!(matches!(app.dialog, Some(Dialog::QuickOpen { .. })));
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 900, 600).unwrap();
        let draw = |app: &mut App| {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 900.0, 600.0);
        };
        draw(&mut app);
        // Type a query into the focused palette field.
        app.ui.push_key(crate::ui::KeyEv {
            sym: 0,
            ctrl: false,
            shift: false,
            utf8: "beta".into(),
        });
        draw(&mut app);
        match &app.dialog {
            Some(Dialog::QuickOpen { matches, files, .. }) => {
                assert_eq!(matches.len(), 1, "{matches:?}");
                assert!(files[matches[0]].path.ends_with("beta.txt"));
            }
            _ => panic!("palette closed while typing"),
        }
        app.ui.push_key(crate::ui::KeyEv {
            sym: xkbcommon::xkb::keysyms::KEY_Return,
            ctrl: false,
            shift: false,
            utf8: String::new(),
        });
        draw(&mut app);
        assert!(app.dialog.is_none(), "Enter opens and closes the palette");
        assert_eq!(
            app.active_doc().unwrap().path.as_deref(),
            Some(dir.join("beta.txt").as_path())
        );
        assert_eq!(app.active_doc().unwrap().text(), "beta body");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quick_open_arrows_escape_and_toggle() {
        let dir = std::env::temp_dir().join(format!(
            "waypad-qo-keys-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.join(f), f).unwrap();
        }
        let store = temp_store("quickopenkeys");
        let mut app = App::new(store, false, true, &[]);
        app.sidebar = Some(Sidebar::new(dir.clone()));
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 800, 500).unwrap();
        let draw = |app: &mut App| {
            let ctx = cairo::Context::new(&surf).unwrap();
            app.draw_frame(&ctx, 800.0, 500.0);
        };
        let key = |sym: u32| crate::ui::KeyEv {
            sym,
            ctrl: false,
            shift: false,
            utf8: String::new(),
        };
        use xkbcommon::xkb::keysyms::*;
        app.exec_action(Action::QuickOpen);
        draw(&mut app);
        // Down selects the second sorted project file, Enter opens it.
        app.ui.push_key(key(KEY_Down));
        app.ui.push_key(key(KEY_Return));
        draw(&mut app);
        assert!(app.dialog.is_none());
        assert_eq!(
            app.active_doc().unwrap().path.as_deref(),
            Some(dir.join("b.txt").as_path())
        );
        // Reopen, verify Escape closes without changing the tab.
        app.exec_action(Action::QuickOpen);
        draw(&mut app);
        app.ui.push_key(key(KEY_Escape));
        draw(&mut app);
        assert!(app.dialog.is_none());
        assert_eq!(
            app.active_doc().unwrap().path.as_deref(),
            Some(dir.join("b.txt").as_path())
        );
        // Pressing Ctrl+P again toggles the palette closed.
        app.exec_action(Action::QuickOpen);
        assert!(matches!(app.dialog, Some(Dialog::QuickOpen { .. })));
        app.exec_action(Action::QuickOpen);
        assert!(app.dialog.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- LSP (client effects applied to the app model) ----

    fn lsp_fixture_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "waypad-{name}-{}-{:x}",
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lsp_diagnostics_convert_utf16_ranges_to_chars() {
        let store = temp_store("lsp-diag");
        let dir = lsp_fixture_dir("lsp-diag");
        let file = dir.join("a.rs");
        std::fs::write(&file, "ok\nxxBADyy\n").unwrap();
        let mut app = App::new(store, false, true, &[]);
        app.open_path(&file);
        let uri = doc_uri(app.active_doc().unwrap()).unwrap();
        // Raw range in UTF-16 units over the ASCII "BAD" span.
        app.lsp_apply(crate::lsp_client::LspEffect::Diagnostics {
            uri: uri.clone(),
            diagnostics: vec![waypad_core::lsp::LspDiagnostic {
                start_line: 1,
                start_char: 2,
                end_line: 1,
                end_char: 5,
                severity: waypad_core::lsp::Severity::Error,
                message: "bad".into(),
                source: Some("fake".into()),
            }],
        });
        let diags = app.lsp.diagnostics_for(&uri);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].start, Pos::new(1, 2));
        assert_eq!(diags[0].end, Pos::new(1, 5));
        assert_eq!(diags[0].message, "bad");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lsp_definition_opens_target_and_moves_caret() {
        let store = temp_store("lsp-def");
        let dir = lsp_fixture_dir("lsp-def");
        let a = dir.join("a.rs");
        let b = dir.join("b.rs");
        std::fs::write(&a, "fn main() { target(); }\n").unwrap();
        std::fs::write(&b, "fn target() {}\n").unwrap();
        let mut app = App::new(store, false, true, &[]);
        app.open_path(&a);
        app.lsp_apply(crate::lsp_client::LspEffect::Definition(
            waypad_core::lsp::LspLocation {
                uri: waypad_core::lsp::path_to_uri(&abs_path(&b)),
                line: 0,
                character: 3,
            },
        ));
        let doc = app.active_doc().unwrap();
        assert_eq!(doc.path.as_deref(), Some(b.as_path()));
        assert_eq!(doc.caret, Pos::new(0, 3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lsp_references_fill_results_and_open_hit_selects() {
        let store = temp_store("lsp-refs");
        let dir = lsp_fixture_dir("lsp-refs");
        let a = dir.join("a.rs");
        let b = dir.join("b.rs");
        std::fs::write(&a, "fn target() {}\nfn main() { target(); }\n").unwrap();
        // "target" starts at utf16 col 9 (the crab is a surrogate
        // pair) = char col 8 on this line.
        std::fs::write(&b, "let \u{1F980} = target;\n").unwrap();
        let mut app = App::new(store, false, true, &[]);
        app.open_path(&a);
        app.active_doc_mut()
            .unwrap()
            .set_caret(Pos::new(0, 3), false);
        let loc = |p: &Path, line: u32, character: u32| waypad_core::lsp::LspLocation {
            uri: waypad_core::lsp::path_to_uri(&abs_path(p)),
            line,
            character,
        };
        app.lsp_apply(crate::lsp_client::LspEffect::References(vec![
            loc(&b, 0, 9),
            loc(&a, 1, 12),
            loc(&a, 0, 3),
        ]));
        // Results panel shows, sorted, with char columns converted.
        assert!(app.find.open && app.find.in_files);
        assert_eq!(app.find.query, "target");
        assert_eq!(app.find.hits.len(), 3);
        assert_eq!(
            app.find
                .hits
                .iter()
                .map(|h| (
                    h.path.file_name().unwrap().to_string_lossy().into_owned(),
                    h.line,
                    h.col
                ))
                .collect::<Vec<_>>(),
            vec![
                ("a.rs".to_string(), 0, 3),
                ("a.rs".to_string(), 1, 12),
                ("b.rs".to_string(), 0, 8),
            ]
        );
        // Clicking (OpenHit) the b.rs hit opens it and selects the word.
        app.exec_action(Action::OpenHit(2));
        let doc = app.active_doc().unwrap();
        assert_eq!(doc.path.as_deref(), Some(b.as_path()));
        assert_eq!(
            doc.selection_range(),
            Some((Pos::new(0, 8), Pos::new(0, 14)))
        );
        // Empty results only set a status note.
        app.lsp_apply(crate::lsp_client::LspEffect::References(vec![]));
        assert_eq!(app.status_msg.as_deref(), Some("No references found"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lsp_menu_mapping_and_toggle() {
        let path = |a: &str, b: &str| vec![a.to_string(), b.to_string()];
        assert!(matches!(
            menu_action(&path("Goto", "Go to Definition")),
            Some(Action::GotoDefinition)
        ));
        assert!(matches!(
            menu_action(&path("Goto", "Show Hover")),
            Some(Action::ShowHover)
        ));
        assert!(matches!(
            menu_action(&path("Goto", "Find All References")),
            Some(Action::FindReferences)
        ));
        assert!(matches!(
            menu_action(&path("View", "LSP")),
            Some(Action::ToggleLsp)
        ));
        let store = temp_store("lsp-toggle");
        let dir = lsp_fixture_dir("lsp-toggle");
        let mut app = App::new(store, false, true, &[]);
        assert!(app.settings.lsp_enabled);
        app.exec_action(Action::ToggleLsp);
        assert!(!app.settings.lsp_enabled);
        app.exec_action(Action::ToggleLsp);
        assert!(app.settings.lsp_enabled);
        // Navigation moved out of Edit/File into the Goto menu.
        let menus = app.build_menus();
        let labels: Vec<&str> = menus.iter().map(|m| m.label).collect();
        assert_eq!(
            labels,
            vec!["File", "Edit", "Goto", "View", "Tabs", "Encoding", "Help"]
        );
        let item_labels = |menu: &str| -> Vec<String> {
            menus
                .iter()
                .find(|m| m.label == menu)
                .unwrap()
                .items
                .iter()
                .filter_map(|i| match i {
                    MenuItem::Action { label, .. } => Some(label.clone()),
                    _ => None,
                })
                .collect()
        };
        let edit_items = item_labels("Edit");
        assert!(!edit_items.iter().any(|l| l == "Go to Definition"));
        assert!(!edit_items.iter().any(|l| l == "Go to Line..."));
        let goto_items = item_labels("Goto");
        for want in [
            "Quick Open...",
            "Go to Definition",
            "Find All References",
            "Go to Line...",
            "Go to Matching Bracket",
            "Toggle Bookmark",
        ] {
            assert!(goto_items.iter().any(|l| l == want), "Goto missing {want}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_pane_keeps_tab_when_only_closed_history_shares_doc() {
        let store = temp_store("merge-history");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("A");
        let id = app.panes[0].tabs[0].doc_id;
        app.exec_action(Action::SplitRow);
        app.active_pane = 0;
        app.exec_action(Action::MirrorToOtherView);
        // Close the mirror: its DocId stays alive in closed_tabs.
        app.active_pane = 1;
        app.exec_action(Action::CloseActiveTab);
        assert_eq!(app.closed_tabs.len(), 1);
        assert!(app.docs.is_shared(id));
        assert!(!live_shared_docs(&app.panes).contains(&id));
        assert_eq!(
            tab_title(
                &app.panes[0].tabs[0],
                &app.docs,
                &live_shared_docs(&app.panes)
            ),
            "A"
        );
        app.exec_action(Action::ClosePane);
        assert_eq!(app.panes.len(), 1);
        assert!(
            app.panes[0].tabs.iter().any(|t| t.doc_id == id),
            "merge must keep the live document view"
        );
    }

    #[test]
    fn keyboard_submenu_navigation_executes_action() {
        let store = temp_store("kbd-submenu");
        let mut app = App::new(store, false, true, &[]);
        app.ui.open_menu = Some("View".to_string());
        let items = app
            .build_menus()
            .into_iter()
            .find(|m| m.label == "View")
            .unwrap()
            .items;
        let sub_idx = items
            .iter()
            .position(|i| matches!(i, MenuItem::Submenu { label, .. } if label == "Tab Width"))
            .unwrap();
        app.ui.menu_sel = Some(sub_idx);
        app.menu_key(xkbcommon::xkb::keysyms::KEY_Right);
        assert_eq!(app.ui.open_submenu.as_deref(), Some("View/Tab Width"));
        // Down selects the first non-separator entry ("2").
        app.menu_key(xkbcommon::xkb::keysyms::KEY_Down);
        app.menu_key(xkbcommon::xkb::keysyms::KEY_Return);
        assert_eq!(app.settings.tab_width, 2);
        assert!(app.ui.open_menu.is_none());
        assert!(app.ui.open_submenu.is_none());
        assert_eq!(app.ui.submenu_sel, None);
    }

    #[test]
    fn replace_one_honours_whole_word() {
        let store = temp_store("replace-whole");
        let mut app = App::new(store, false, true, &[]);
        app.active_doc_mut().unwrap().insert("cat category cat");
        app.find.open = true;
        app.find.query = "cat".into();
        app.find.replacement = "dog".into();
        app.find.whole_word = true;
        // Select the "cat" inside "category".
        app.active_doc_mut().unwrap().anchor = Some(Pos::new(0, 4));
        app.active_doc_mut().unwrap().caret = Pos::new(0, 7);
        app.replace_one();
        assert_eq!(app.active_doc().unwrap().text(), "cat category cat");
    }

    #[test]
    fn ctrl_h_leaves_in_files_mode() {
        let store = temp_store("find-modes");
        let mut app = App::new(store, false, true, &[]);
        app.open_find(false);
        app.find.in_files = true;
        app.open_find(true);
        assert!(app.find.replace);
        assert!(!app.find.in_files);
        assert_eq!(app.ui.focus.as_deref(), Some("find_r"));
    }

    #[test]
    fn no_session_does_not_hold_lock() {
        let store = temp_store("no-session-lock");
        let app = App::new(store.clone(), false, false, &[]);
        assert!(app.session_lock.is_none());
        let other = App::new(store, false, true, &[]);
        assert!(other.session_lock.is_some());
    }
}
