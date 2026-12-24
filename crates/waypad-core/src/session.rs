//! Serializable session state: everything needed to bring the editor
//! back exactly as it was. Written by `persist::Store` as JSON.

use serde::{Deserialize, Serialize};

pub const SESSION_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Session {
    pub version: u32,
    pub window: WindowSession,
    pub layout: LayoutNode,
    pub panes: Vec<PaneSession>,
    pub active_pane: usize,
    pub settings: EditorSettings,
    /// Monotonic counter behind "Untitled-N" names.
    pub untitled_counter: usize,
    /// Most recently opened/saved paths, newest first.
    pub recent_files: Vec<String>,
    /// Open folder sidebar (root, expanded dirs, width, visibility).
    pub sidebar: Option<SidebarState>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            version: SESSION_VERSION,
            window: WindowSession::default(),
            layout: LayoutNode::Leaf { pane: 0 },
            panes: vec![PaneSession::default()],
            active_pane: 0,
            settings: EditorSettings::default(),
            untitled_counter: 0,
            recent_files: Vec::new(),
            sidebar: None,
        }
    }
}

/// Serializable folder-sidebar state for one window.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct SidebarState {
    pub root: String,
    /// Expanded directory paths (lossy UTF-8).
    pub expanded: Vec<String>,
    pub scroll: f64,
    pub width: f64,
    pub visible: bool,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self {
            root: String::new(),
            expanded: Vec::new(),
            scroll: 0.0,
            width: 220.0,
            visible: true,
        }
    }
}

/// Repair a window's panes/layout/active indices: at least one pane,
/// layout referencing existing panes, every pane once, active indices
/// in range.
fn sanitize_window(panes: &mut Vec<PaneSession>, layout: &mut LayoutNode, active_pane: &mut usize) {    if panes.is_empty() {
        panes.push(PaneSession::default());
    }
    for p in panes.iter_mut() {
        if !p.tabs.is_empty() {
            p.active = p.active.min(p.tabs.len() - 1);
        } else {
            p.active = 0;
        }
    }
    // Rebuild a simple row tree from the given leaves.
    fn tree_from_leaves(leaves: &[usize]) -> LayoutNode {
        match leaves {
            [] => LayoutNode::Leaf { pane: 0 },
            [one] => LayoutNode::Leaf { pane: *one },
            [first, rest @ ..] => LayoutNode::Split {
                dir: SplitDir::Row,
                ratio: 0.5,
                first: Box::new(LayoutNode::Leaf { pane: *first }),
                second: Box::new(tree_from_leaves(rest)),
            },
        }
    }
    // A leaf pointing past the pane list, or one pane drawn twice,
    // means a corrupt tree: rebuild it from the valid unique leaves.
    let mut seen = std::collections::HashSet::new();
    let leaves = layout.leaves();
    let corrupt = leaves.is_empty()
        || leaves.iter().any(|p| *p >= panes.len() || !seen.insert(*p));
    if corrupt {
        let mut uniq = std::collections::HashSet::new();
        let unique: Vec<usize> = leaves
            .iter()
            .copied()
            .filter(|p| *p < panes.len() && uniq.insert(*p))
            .collect();
        *layout = tree_from_leaves(&unique);
    }
    // A pane missing from the tree would be invisible yet persist
    // forever: append it by splitting the first leaf.
    for p in 0..panes.len() {
        if !layout.leaves().contains(&p) {
            let first = layout.leaves().first().copied().unwrap_or(0);
            layout.split(first, p, SplitDir::Row);
        }
    }
    if layout.leaves().is_empty() {
        *layout = LayoutNode::Leaf { pane: 0 };
    }
    clamp_layout(layout);
    *active_pane = (*active_pane).min(panes.len() - 1);
}

/// Keep split ratios finite and inside the interactive clamp range.
fn clamp_layout(node: &mut LayoutNode) {
    match node {
        LayoutNode::Leaf { .. } => {}
        LayoutNode::Split {
            ratio,
            first,
            second,
            ..
        } => {
            if !ratio.is_finite() {
                *ratio = 0.5;
            } else {
                *ratio = ratio.clamp(0.05, 0.95);
            }
            clamp_layout(first);
            clamp_layout(second);
        }
    }
}

/// Clamp restored window dimensions so corrupt session values cannot
/// overflow later SHM size math.
fn sanitize_window_size(window: &mut WindowSession) {
    window.width = window.width.clamp(320, 16_384);
    window.height = window.height.clamp(240, 16_384);
}

impl Session {
    /// Repair a session loaded from disk.
    pub fn sanitize(mut self) -> Self {
        sanitize_window(&mut self.panes, &mut self.layout, &mut self.active_pane);
        sanitize_window_size(&mut self.window);
        if self.version == 0 {
            self.version = SESSION_VERSION;
        }
        self
    }

    /// Split pane `pane`, creating a new empty pane. Returns its id.
    pub fn split(&mut self, pane: usize, dir: SplitDir) -> usize {
        let new_pane = self.panes.len();
        self.panes.push(PaneSession::default());
        self.layout.split(pane, new_pane, dir);
        self.active_pane = new_pane;
        new_pane
    }

    /// Close a pane. The last pane cannot be closed. Panes after it
    /// are renumbered in the layout.
    pub fn close_pane(&mut self, pane: usize) -> bool {
        if self.panes.len() <= 1 {
            return false;
        }
        if pane >= self.panes.len() {
            return false;
        }
        let layout = std::mem::replace(&mut self.layout, LayoutNode::Leaf { pane: 0 });
        self.layout = layout
            .remove_pane(pane)
            .unwrap_or(LayoutNode::Leaf { pane: 0 });
        self.layout.renumber(pane);
        self.panes.remove(pane);
        if pane < self.active_pane {
            self.active_pane -= 1;
        }
        self.active_pane = self.active_pane.min(self.panes.len() - 1);
        true
    }
}

/// One window's slice of a [`Session`]: its own size/layout/panes
/// plus the (per-window copy of the) global settings. Multi-window
/// launches persist each extra window as one of these in its own
/// slot file (`windows/<id>.json`, see `persist::Store`); the first
/// window keeps living in `session.json` as a plain `Session`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct WindowState {
    pub id: String,
    pub window: WindowSession,
    pub layout: LayoutNode,
    pub panes: Vec<PaneSession>,
    pub active_pane: usize,
    pub settings: EditorSettings,
    pub untitled_counter: usize,
    pub recent_files: Vec<String>,
    pub sidebar: Option<SidebarState>,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            id: "main".into(),
            window: WindowSession::default(),
            layout: LayoutNode::Leaf { pane: 0 },
            panes: vec![PaneSession::default()],
            active_pane: 0,
            settings: EditorSettings::default(),
            untitled_counter: 0,
            recent_files: Vec::new(),
            sidebar: None,
        }
    }
}

impl WindowState {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            ..Self::default()
        }
    }

    /// Repair a state loaded from disk (see [`Session::sanitize`]).
    pub fn sanitize(mut self) -> Self {
        sanitize_window(&mut self.panes, &mut self.layout, &mut self.active_pane);
        sanitize_window_size(&mut self.window);
        if self.id.is_empty() {
            self.id = "main".into();
        }
        self
    }

    /// Extract this window's state from a full session snapshot.
    pub fn from_session(id: &str, s: &Session) -> Self {
        Self {
            id: id.into(),
            window: s.window.clone(),
            layout: s.layout.clone(),
            panes: s.panes.clone(),
            active_pane: s.active_pane,
            settings: s.settings.clone(),
            untitled_counter: s.untitled_counter,
            recent_files: s.recent_files.clone(),
            sidebar: s.sidebar.clone(),
        }
    }

    /// Rebuild a full session whose top-level fields are this window.
    pub fn to_session(&self) -> Session {
        Session {
            version: SESSION_VERSION,
            window: self.window.clone(),
            layout: self.layout.clone(),
            panes: self.panes.clone(),
            active_pane: self.active_pane,
            settings: self.settings.clone(),
            untitled_counter: self.untitled_counter,
            recent_files: self.recent_files.clone(),
            sidebar: self.sidebar.clone(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct WindowSession {
    pub width: u32,
    pub height: u32,
    pub maximized: bool,
    /// Compositor-issued xdg-session-management id: lets the next
    /// launch restore the window's position/size/workspace where the
    /// compositor supports the protocol (KWin).
    pub session_id: Option<String>,
}

impl Default for WindowSession {
    fn default() -> Self {
        Self {
            width: 1100,
            height: 760,
            maximized: false,
            session_id: None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct EditorSettings {
    pub font_size: f64,
    /// Folder sidebar text size (independent of the editor font).
    pub sidebar_font_size: f64,
    pub dark_theme: bool,
    pub tab_width: usize,
    pub show_line_numbers: bool,
    pub word_wrap: bool,
    pub show_indent_guides: bool,
    pub show_whitespace: bool,
    /// Spawn external language servers for supported files
    /// (diagnostics, hover, go-to-definition). Missing server
    /// binaries are silently skipped.
    pub lsp_enabled: bool,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            font_size: 13.0,
            sidebar_font_size: 12.0,
            dark_theme: false,
            tab_width: 4,
            show_line_numbers: true,
            word_wrap: false,
            show_indent_guides: true,
            show_whitespace: false,
            lsp_enabled: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct PaneSession {
    pub tabs: Vec<TabSession>,
    pub active: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct TabSession {
    pub id: String,
    /// File path, empty for untitled buffers.
    pub path: Option<String>,
    /// Tab label (used for untitled buffers, and as fallback).
    pub title: String,
    pub dirty: bool,
    /// Backup file name inside the backup dir (only for dirty buffers).
    pub backup: Option<String>,
    pub caret: (usize, usize),
    pub anchor: Option<(usize, usize)>,
    pub scroll: f64,
    pub scroll_x: f64,
    /// "lf" | "crlf" | "cr"
    pub line_ending: String,
    /// "utf-8" | "utf-16le" | "utf-16be" | "latin1"
    pub encoding: String,
    /// Syntax override ("" = auto detect from the file name).
    pub language: String,
    /// Bounded preview of a huge file: never editable/saveable.
    pub readonly: bool,
    pub bom: bool,
}

impl Default for TabSession {
    fn default() -> Self {
        Self {
            id: String::new(),
            path: None,
            title: "new".into(),
            dirty: false,
            backup: None,
            caret: (0, 0),
            anchor: None,
            scroll: 0.0,
            scroll_x: 0.0,
            line_ending: "lf".into(),
            encoding: "utf-8".into(),
            language: String::new(),
            readonly: false,
            bom: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LayoutNode {
    Leaf {
        pane: usize,
    },
    Split {
        dir: SplitDir,
        ratio: f64,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SplitDir {
    /// Side by side (vertical divider).
    Row,
    /// Stacked (horizontal divider).
    Column,
}

impl LayoutNode {
    pub fn leaves(&self) -> Vec<usize> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves(&self, out: &mut Vec<usize>) {
        match self {
            LayoutNode::Leaf { pane } => out.push(*pane),
            LayoutNode::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
        }
    }

    /// Replace the leaf for `target` with a split of itself and `new_pane`.
    pub fn split(&mut self, target: usize, new_pane: usize, dir: SplitDir) {
        match self {
            LayoutNode::Leaf { pane } if *pane == target => {
                let old = LayoutNode::Leaf { pane: *pane };
                *self = LayoutNode::Split {
                    dir,
                    ratio: 0.5,
                    first: Box::new(old),
                    second: Box::new(LayoutNode::Leaf { pane: new_pane }),
                };
            }
            LayoutNode::Leaf { .. } => {}
            LayoutNode::Split { first, second, .. } => {
                first.split(target, new_pane, dir);
                second.split(target, new_pane, dir);
            }
        }
    }

    /// Remove `pane`'s leaf. Returns the replacement tree for the
    /// subtree; `None` when the subtree was exactly that leaf.
    pub fn remove_pane(self, pane: usize) -> Option<LayoutNode> {
        match self {
            LayoutNode::Leaf { pane: p } => {
                if p == pane {
                    None
                } else {
                    Some(LayoutNode::Leaf { pane: p })
                }
            }
            LayoutNode::Split {
                dir,
                ratio,
                first,
                second,
            } => {
                let a = first.remove_pane(pane);
                let b = second.remove_pane(pane);
                match (a, b) {
                    (Some(a), Some(b)) => Some(LayoutNode::Split {
                        dir,
                        ratio,
                        first: Box::new(a),
                        second: Box::new(b),
                    }),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                }
            }
        }
    }

    /// Shift pane ids greater than `removed` down by one.
    pub fn renumber(&mut self, removed: usize) {
        match self {
            LayoutNode::Leaf { pane } => {
                if *pane > removed {
                    *pane -= 1;
                }
            }
            LayoutNode::Split { first, second, .. } => {
                first.renumber(removed);
                second.renumber(removed);
            }
        }
    }

    /// Find the split node containing `pane` and adjust its ratio.
    pub fn set_ratio(&mut self, path: &[usize], ratio: f64) {
        let mut node = self;
        for step in path {
            match node {
                LayoutNode::Split { first, second, .. } => {
                    node = if *step == 0 { first } else { second };
                }
                LayoutNode::Leaf { .. } => return,
            }
        }
        if let LayoutNode::Split { ratio: r, .. } = node {
            *r = ratio.clamp(0.05, 0.95);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_remove() {
        let mut s = Session::default();
        let b = s.split(0, SplitDir::Row);
        assert_eq!(b, 1);
        assert_eq!(s.layout.leaves(), vec![0, 1]);
        let c = s.split(1, SplitDir::Column);
        assert_eq!(c, 2);
        assert_eq!(s.layout.leaves(), vec![0, 1, 2]);
        assert!(s.close_pane(1));
        // Pane 2 is renumbered to 1, layout keeps two leaves.
        assert_eq!(s.layout.leaves(), vec![0, 1]);
        assert_eq!(s.panes.len(), 2);
    }

    #[test]
    fn close_pane_keeps_active_when_later_pane_closes() {
        let mut s = Session::default();
        s.split(0, SplitDir::Row);
        s.split(1, SplitDir::Column);
        s.active_pane = 1;
        assert!(s.close_pane(2));
        assert_eq!(s.active_pane, 1, "closing a later pane must not move focus");
        assert!(s.close_pane(0));
        assert_eq!(s.active_pane, 0);
        assert_eq!(s.panes.len(), 1);
    }

    #[test]
    fn sanitize_clamps_ratios_and_window_size() {
        let mut s = Session::default();
        s.split(0, SplitDir::Row);
        s.window.width = u32::MAX;
        s.window.height = 0;
        if let LayoutNode::Split { ratio, .. } = &mut s.layout {
            *ratio = f64::NAN;
        }
        let mut s = s.sanitize();
        assert_eq!(s.window.width, 16_384);
        assert_eq!(s.window.height, 240);
        match &mut s.layout {
            LayoutNode::Split { ratio, .. } => {
                assert_eq!(*ratio, 0.5);
                *ratio = 99.0;
            }
            _ => panic!("expected split"),
        }
        // A large finite ratio is clamped on the next sanitize too.
        let s = s.sanitize();
        match s.layout {
            LayoutNode::Split { ratio, .. } => assert_eq!(ratio, 0.95),
            _ => panic!("expected split"),
        }
    }

    #[test]
    fn cannot_close_last_pane() {
        let mut s = Session::default();
        assert!(!s.close_pane(0));
    }

    #[test]
    fn window_session_id_roundtrip() {
        // Old sessions (written before session_id existed) still load.
        let w: WindowSession =
            serde_json::from_str(r#"{"width":800,"height":600,"maximized":true}"#).unwrap();
        assert_eq!(w.session_id, None);
        assert_eq!(w.width, 800);
        // A compositor-issued id survives a save/load cycle.
        let w = WindowSession {
            width: 800,
            height: 600,
            maximized: false,
            session_id: Some("abc".into()),
        };
        let back: WindowSession =
            serde_json::from_str(&serde_json::to_string(&w).unwrap()).unwrap();
        assert_eq!(back.session_id.as_deref(), Some("abc"));
    }

    #[test]
    fn sanitize_repairs() {
        let mut s = Session::default();
        s.panes.clear();
        s.active_pane = 7;
        s.layout = LayoutNode::Leaf { pane: 9 };
        let s = s.sanitize();
        assert_eq!(s.panes.len(), 1);
        assert_eq!(s.active_pane, 0);
        assert_eq!(s.layout, LayoutNode::Leaf { pane: 0 });
    }

    #[test]
    fn sanitize_keeps_every_pane_in_the_layout() {
        // A pane missing from the tree is invisible but would persist
        // forever: sanitize appends it.
        let mut s = Session::default();
        s.split(0, SplitDir::Row);
        s.layout = LayoutNode::Leaf { pane: 0 };
        let s = s.sanitize();
        let mut leaves = s.layout.leaves();
        leaves.sort();
        assert_eq!(leaves, vec![0, 1], "both panes are reachable");
        // A duplicated leaf draws one pane twice: it collapses.
        let mut s = Session::default();
        s.layout = LayoutNode::Split {
            dir: SplitDir::Row,
            ratio: 0.5,
            first: Box::new(LayoutNode::Leaf { pane: 0 }),
            second: Box::new(LayoutNode::Leaf { pane: 0 }),
        };
        let s = s.sanitize();
        assert_eq!(s.layout.leaves(), vec![0]);
    }

    #[test]
    fn window_state_roundtrips_through_session() {
        let mut s = Session::default();
        s.split(0, SplitDir::Column);
        s.window.width = 900;
        s.untitled_counter = 7;
        s.recent_files = vec!["/tmp/a.txt".into()];
        s.sidebar = Some(SidebarState {
            root: "/tmp/proj".into(),
            expanded: vec!["/tmp/proj".into(), "/tmp/proj/src".into()],
            scroll: 42.0,
            width: 300.0,
            visible: false,
        });
        let w = WindowState::from_session("win-1", &s);
        assert_eq!(w.id, "win-1");
        assert_eq!(w.panes.len(), 2);
        let back = w.to_session();
        assert_eq!(back.window.width, 900);
        assert_eq!(back.active_pane, 1);
        assert_eq!(back.untitled_counter, 7);
        assert_eq!(back.recent_files, vec!["/tmp/a.txt".to_string()]);
        assert_eq!(back.layout.leaves(), vec![0, 1]);
        let sb = back.sidebar.expect("sidebar roundtrips");
        assert_eq!(sb.root, "/tmp/proj");
        assert_eq!(sb.expanded.len(), 2);
        assert_eq!(sb.width, 300.0);
        assert!(!sb.visible);
        // Sessions written before the sidebar field still load.
        let old: Session = serde_json::from_str("{}").unwrap();
        assert!(old.sidebar.is_none());
        let old_w: WindowState = serde_json::from_str("{}").unwrap();
        assert!(old_w.sidebar.is_none());
        assert_eq!(SidebarState::default().width, 220.0);
        assert!(SidebarState::default().visible);
    }

    #[test]
    fn window_state_sanitize_repairs() {
        let mut w = WindowState::new("");
        w.panes.clear();
        w.active_pane = 5;
        w.layout = LayoutNode::Leaf { pane: 9 };
        let w = w.sanitize();
        assert_eq!(w.id, "main");
        assert_eq!(w.panes.len(), 1);
        assert_eq!(w.active_pane, 0);
        assert_eq!(w.layout, LayoutNode::Leaf { pane: 0 });
    }

    #[test]
    fn ratio_clamped() {
        let mut l = LayoutNode::Split {
            dir: SplitDir::Row,
            ratio: 0.5,
            first: Box::new(LayoutNode::Leaf { pane: 0 }),
            second: Box::new(LayoutNode::Leaf { pane: 1 }),
        };
        l.set_ratio(&[], 0.0);
        match l {
            LayoutNode::Split { ratio, .. } => assert_eq!(ratio, 0.05),
            _ => panic!(),
        }
    }
}
