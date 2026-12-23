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
    /// Root of the open folder sidebar (Sublime-style folder tree).
    pub folder: Option<String>,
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
            folder: None,
        }
    }
}

impl Session {
    /// Repair a session loaded from disk: at least one pane, layout
    /// referencing existing panes, active indices in range.
    pub fn sanitize(mut self) -> Self {
        if self.panes.is_empty() {
            self.panes.push(PaneSession::default());
        }
        for p in &mut self.panes {
            if !p.tabs.is_empty() {
                p.active = p.active.min(p.tabs.len() - 1);
            } else {
                p.active = 0;
            }
        }
        let valid: Vec<usize> = self.layout.leaves();
        if valid.is_empty() {
            self.layout = LayoutNode::Leaf { pane: 0 };
        } else {
            for p in valid {
                if p >= self.panes.len() {
                    self.layout = LayoutNode::Leaf { pane: 0 };
                    break;
                }
            }
        }
        self.active_pane = self.active_pane.min(self.panes.len() - 1);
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
        self.active_pane = self.active_pane.saturating_sub(1).min(self.panes.len() - 1);
        true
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
    pub dark_theme: bool,
    pub tab_width: usize,
    pub show_line_numbers: bool,
    pub word_wrap: bool,
    pub show_indent_guides: bool,
    pub show_whitespace: bool,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            font_size: 13.0,
            dark_theme: false,
            tab_width: 4,
            show_line_numbers: true,
            word_wrap: false,
            show_indent_guides: true,
            show_whitespace: false,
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
