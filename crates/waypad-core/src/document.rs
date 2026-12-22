//! A text document: buffer + caret/selection + undo/redo + file I/O.
//!
//! Undo is step-based: one user action = one `UndoStep` holding the
//! primitive edits it performed (a selection replacement is a delete
//! followed by an insert in the same step). Consecutive typing or
//! deleting merges into the previous step until the caret moves or
//! another action breaks the group, matching  undo.

use std::io;
use std::path::{Path, PathBuf};

use crate::buffer::{byte_of, char_len, Pos, TextBuffer};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineEnding {
    #[default]
    Lf,
    Crlf,
    Cr,
}

impl LineEnding {
    pub fn detect(text: &str) -> Self {
        let crlf = text.matches("\r\n").count();
        let cr = text.matches('\r').count() - crlf;
        if crlf > 0 && crlf >= cr {
            LineEnding::Crlf
        } else if cr > 0 {
            LineEnding::Cr
        } else {
            LineEnding::Lf
        }
    }

    /// Normalize any line ending to LF for the in-memory buffer.
    pub fn normalize(self, text: &str) -> String {
        match self {
            LineEnding::Lf => text.to_string(),
            LineEnding::Crlf => text.replace("\r\n", "\n"),
            LineEnding::Cr => text.replace('\r', "\n"),
        }
    }

    /// Convert LF-normalized text back to this line ending.
    pub fn apply(self, text: &str) -> String {
        match self {
            LineEnding::Lf => text.to_string(),
            LineEnding::Crlf => text.replace('\n', "\r\n"),
            LineEnding::Cr => text.replace('\n', "\r"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LineEnding::Lf => "LF",
            LineEnding::Crlf => "CRLF",
            LineEnding::Cr => "CR",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            LineEnding::Lf => "Unix (LF)",
            LineEnding::Crlf => "Windows (CRLF)",
            LineEnding::Cr => "Macintosh (CR)",
        }
    }
}

/// End position of `text` when laid out starting at `start`.
pub fn advance(start: Pos, text: &str) -> Pos {
    let mut parts = text.split('\n').peekable();
    let mut line = start.line;
    let mut col = start.col;
    while let Some(part) = parts.next() {
        if parts.peek().is_some() {
            line += 1;
            col = 0;
        } else {
            col += char_len(part);
        }
    }
    Pos::new(line, col)
}

#[derive(Clone, Debug)]
struct Edit {
    start: Pos,
    removed: String,
    inserted: String,
}

#[derive(Clone, Debug)]
struct UndoStep {
    edits: Vec<Edit>,
    caret_before: Pos,
    anchor_before: Option<Pos>,
    caret_after: Pos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Movement {
    Left,
    Right,
    Up,
    Down,
    WordLeft,
    WordRight,
    Home,
    End,
    DocStart,
    DocEnd,
    PageUp,
    PageDown,
}

const UNDO_LIMIT: usize = 10_000;

pub struct Document {
    pub id: String,
    pub buffer: TextBuffer,
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub caret: Pos,
    pub anchor: Option<Pos>,
    pub line_ending: LineEnding,
    pub bom: bool,
    /// Shown in the tab for untitled buffers.
    pub untitled_title: String,
    /// Monotonic edit counter (backup scheduling compares it).
    pub revision: u64,
    /// Preferred column kept by vertical movement.
    goal_col: Option<usize>,
    undo: Vec<UndoStep>,
    redo: Vec<UndoStep>,
    /// The last step can absorb the next contiguous typing/deleting.
    mergeable: bool,
}

impl Document {
    pub fn new_untitled(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            buffer: TextBuffer::new(),
            path: None,
            dirty: false,
            caret: Pos::default(),
            anchor: None,
            line_ending: LineEnding::Lf,
            bom: false,
            untitled_title: title.into(),
            revision: 0,
            goal_col: None,
            undo: Vec::new(),
            redo: Vec::new(),
            mergeable: false,
        }
    }

    pub fn from_text(id: impl Into<String>, text: &str, path: Option<PathBuf>) -> Self {
        let le = LineEnding::detect(text);
        let mut doc = Self::new_untitled(id, "new");
        doc.buffer = TextBuffer::from_text(&le.normalize(text));
        doc.path = path;
        doc.line_ending = le;
        doc
    }

    pub fn open(id: impl Into<String>, path: &Path) -> io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
        let text = String::from_utf8_lossy(if bom { &bytes[3..] } else { &bytes }).into_owned();
        let le = LineEnding::detect(&text);
        let mut doc = Self::new_untitled(id, "new");
        doc.buffer = TextBuffer::from_text(&le.normalize(&text));
        doc.path = Some(path.to_path_buf());
        doc.line_ending = le;
        doc.bom = bom;
        Ok(doc)
    }

    pub fn title(&self) -> String {
        match &self.path {
            Some(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string()),
            None => self.untitled_title.clone(),
        }
    }

    pub fn text(&self) -> String {
        self.buffer.to_text()
    }

    pub fn text_with_line_ending(&self) -> String {
        self.line_ending.apply(&self.buffer.to_text())
    }

    pub fn len_lines(&self) -> usize {
        self.buffer.line_count()
    }

    /// Write the buffer to `path` (or the current path), restoring
    /// line endings and BOM. Clears the dirty flag.
    pub fn save(&mut self) -> io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "buffer has no file name",
            ));
        };
        let mut bytes = Vec::new();
        if self.bom {
            bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        }
        bytes.extend_from_slice(self.text_with_line_ending().as_bytes());
        std::fs::write(&path, bytes)?;
        self.dirty = false;
        Ok(())
    }

    pub fn save_as(&mut self, path: &Path) -> io::Result<()> {
        self.path = Some(path.to_path_buf());
        self.save()
    }

    // ---- selection ----

    pub fn selection_range(&self) -> Option<(Pos, Pos)> {
        let a = self.anchor?;
        if a == self.caret {
            return None;
        }
        Some(if a < self.caret {
            (a, self.caret)
        } else {
            (self.caret, a)
        })
    }

    pub fn selected_text(&self) -> Option<String> {
        let (lo, hi) = self.selection_range()?;
        Some(self.buffer.slice(lo, hi))
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(Pos::new(0, 0));
        self.caret = self.buffer.doc_end();
        self.goal_col = None;
        self.mergeable = false;
    }

    pub fn clear_selection(&mut self) {
        self.anchor = None;
    }

    pub fn select_word_at(&mut self, pos: Pos) {
        let (lo, hi) = self.buffer.word_span(pos);
        self.anchor = Some(lo);
        self.caret = hi;
        self.mergeable = false;
    }

    pub fn select_line_at(&mut self, pos: Pos) {
        let line = pos.line.min(self.buffer.line_count() - 1);
        self.anchor = Some(Pos::new(line, 0));
        self.caret = if line + 1 < self.buffer.line_count() {
            Pos::new(line + 1, 0)
        } else {
            self.buffer.line_end(line)
        };
        self.mergeable = false;
    }

    pub fn selected_line_count(&self) -> usize {
        match self.selection_range() {
            Some((lo, hi)) => {
                let mut n = hi.line - lo.line + 1;
                if hi.col == 0 && hi.line > lo.line {
                    n -= 1;
                }
                n.max(1)
            }
            None => 1,
        }
    }

    // ---- caret movement ----

    pub fn set_caret(&mut self, pos: Pos, select: bool) {
        let pos = self.buffer.clamp(pos);
        if select {
            if self.anchor.is_none() {
                self.anchor = Some(self.caret);
            }
        } else {
            self.anchor = None;
        }
        self.caret = pos;
        self.goal_col = None;
        self.mergeable = false;
    }

    pub fn move_caret(&mut self, m: Movement, select: bool, page_lines: usize) {
        let old = self.caret;
        // Collapse an existing selection first when not extending.
        if !select {
            if let Some((lo, hi)) = self.selection_range() {
                self.caret = match m {
                    Movement::Left | Movement::WordLeft | Movement::Home | Movement::DocStart => lo,
                    Movement::Right | Movement::WordRight | Movement::End | Movement::DocEnd => hi,
                    _ => old,
                };
                self.anchor = None;
                if matches!(
                    m,
                    Movement::Left
                        | Movement::Right
                        | Movement::WordLeft
                        | Movement::WordRight
                        | Movement::Home
                        | Movement::End
                        | Movement::DocStart
                        | Movement::DocEnd
                ) {
                    self.goal_col = None;
                    self.mergeable = false;
                    return;
                }
            }
        }
        let line_len = self.buffer.line_len(self.caret.line);
        let next = match m {
            Movement::Left => self.buffer.prev_pos(self.caret),
            Movement::Right => self.buffer.next_pos(self.caret),
            Movement::WordLeft => self.buffer.word_left(self.caret),
            Movement::WordRight => self.buffer.word_right(self.caret),
            Movement::Home => {
                let line = self.buffer.line(self.caret.line);
                let first = line.chars().position(|c| !c.is_whitespace()).unwrap_or(0);
                if self.caret.col == first {
                    Pos::new(self.caret.line, 0)
                } else {
                    Pos::new(self.caret.line, first)
                }
            }
            Movement::End => Pos::new(self.caret.line, line_len),
            Movement::DocStart => Pos::new(0, 0),
            Movement::DocEnd => self.buffer.doc_end(),
            Movement::Up | Movement::Down | Movement::PageUp | Movement::PageDown => {
                let goal = self.goal_col.unwrap_or(self.caret.col);
                let delta: isize = match m {
                    Movement::Up => -1,
                    Movement::Down => 1,
                    Movement::PageUp => -(page_lines.max(1) as isize),
                    _ => page_lines.max(1) as isize,
                };
                let max_line = self.buffer.line_count() as isize - 1;
                let line = (self.caret.line as isize + delta).clamp(0, max_line) as usize;
                let col = goal.min(self.buffer.line_len(line));
                self.goal_col = Some(goal);
                Pos::new(line, col)
            }
        };
        if matches!(
            m,
            Movement::Up | Movement::Down | Movement::PageUp | Movement::PageDown
        ) {
            // goal_col already set above
        } else {
            self.goal_col = None;
        }
        if select {
            if self.anchor.is_none() {
                self.anchor = Some(old);
            }
        } else {
            self.anchor = None;
        }
        self.caret = next;
        self.mergeable = false;
    }

    /// Caret position for a click, preserving a selection when asked.
    pub fn click_caret(&mut self, pos: Pos, select: bool) {
        self.set_caret(pos, select);
    }

    // ---- editing ----

    pub fn insert(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let caret_before = self.caret;
        let anchor_before = self.anchor;
        let mut edits = Vec::new();
        if let Some((lo, hi)) = self.selection_range() {
            let removed = self.buffer.delete(lo, hi);
            edits.push(Edit {
                start: lo,
                removed,
                inserted: String::new(),
            });
            self.caret = lo;
            self.anchor = None;
        }
        let start = self.caret;
        self.caret = self.buffer.insert(start, text);
        edits.push(Edit {
            start,
            removed: String::new(),
            inserted: text.to_string(),
        });
        self.finish_edit(caret_before, anchor_before, edits);
    }

    pub fn delete_selection(&mut self) -> bool {
        let Some((lo, hi)) = self.selection_range() else {
            return false;
        };
        let caret_before = self.caret;
        let anchor_before = self.anchor;
        let removed = self.buffer.delete(lo, hi);
        self.caret = lo;
        self.anchor = None;
        self.finish_edit(
            caret_before,
            anchor_before,
            vec![Edit {
                start: lo,
                removed,
                inserted: String::new(),
            }],
        );
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.delete_selection() {
            self.mergeable = false;
            return true;
        }
        if self.caret == Pos::new(0, 0) {
            return false;
        }
        let caret_before = self.caret;
        let hi = self.caret;
        let lo = self.buffer.prev_pos(hi);
        let removed = self.buffer.delete(lo, hi);
        self.caret = lo;
        self.finish_edit(
            caret_before,
            None,
            vec![Edit {
                start: lo,
                removed,
                inserted: String::new(),
            }],
        );
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.delete_selection() {
            self.mergeable = false;
            return true;
        }
        let lo = self.caret;
        if lo == self.buffer.doc_end() {
            return false;
        }
        let hi = self.buffer.next_pos(lo);
        let removed = self.buffer.delete(lo, hi);
        self.finish_edit(
            lo,
            None,
            vec![Edit {
                start: lo,
                removed,
                inserted: String::new(),
            }],
        );
        true
    }

    /// Insert a newline keeping the current line's indentation.
    pub fn newline(&mut self) {
        let line = self.buffer.line(self.caret.line);
        let indent: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let indent = if self.caret.col < indent.chars().count() {
            String::new()
        } else {
            indent
        };
        let text = if indent.is_empty() {
            "\n".to_string()
        } else {
            format!("\n{indent}")
        };
        self.insert(&text);
        self.mergeable = false;
    }

    fn finish_edit(&mut self, caret_before: Pos, anchor_before: Option<Pos>, edits: Vec<Edit>) {
        self.dirty = true;
        self.revision += 1;
        self.goal_col = None;
        self.redo.clear();
        // Try to merge into the last step: contiguous typing or
        // backspacing keeps one undo unit, like familiar editors.
        if self.mergeable && edits.len() == 1 {
            if let Some(step) = self.undo.last_mut() {
                if let Some(last) = step.edits.last_mut() {
                    let e = &edits[0];
                    let merge = if last.removed.is_empty() && e.removed.is_empty() {
                        advance(last.start, &last.inserted) == e.start
                    } else if last.inserted.is_empty() && e.inserted.is_empty() {
                        advance(e.start, &e.removed) == last.start || e.start == last.start
                    } else {
                        false
                    };
                    if merge {
                        if last.removed.is_empty() {
                            last.inserted.push_str(&e.inserted);
                        } else if e.start < last.start {
                            // Backspace: prepend.
                            last.start = e.start;
                            last.removed = format!("{}{}", e.removed, last.removed);
                        } else {
                            // Forward delete: append.
                            last.removed.push_str(&e.removed);
                        }
                        step.caret_after = self.caret;
                        self.mergeable = true;
                        return;
                    }
                }
            }
        }
        self.undo.push(UndoStep {
            edits,
            caret_before,
            anchor_before,
            caret_after: self.caret,
        });
        if self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.mergeable = true;
        self.anchor = None;
    }

    pub fn undo(&mut self) -> bool {
        let Some(step) = self.undo.pop() else {
            return false;
        };
        for e in step.edits.iter().rev() {
            let end = advance(e.start, &e.inserted);
            self.buffer.delete(e.start, end);
            self.buffer.insert(e.start, &e.removed);
        }
        self.caret = step.caret_before;
        self.anchor = step.anchor_before;
        self.goal_col = None;
        self.mergeable = false;
        self.dirty = true;
        self.revision += 1;
        self.redo.push(step);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(step) = self.redo.pop() else {
            return false;
        };
        for e in step.edits.iter() {
            let end = advance(e.start, &e.removed);
            self.buffer.delete(e.start, end);
            self.buffer.insert(e.start, &e.inserted);
        }
        self.caret = step.caret_after;
        self.anchor = None;
        self.goal_col = None;
        self.mergeable = false;
        self.dirty = true;
        self.revision += 1;
        self.undo.push(step);
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Convenience for replacing an arbitrary range (find/replace).
    pub fn replace_range(&mut self, lo: Pos, hi: Pos, text: &str) {
        let caret_before = self.caret;
        let mut edits = Vec::new();
        if lo < hi {
            let removed = self.buffer.delete(lo, hi);
            edits.push(Edit {
                start: lo,
                removed,
                inserted: String::new(),
            });
        }
        self.buffer.insert(lo, text);
        edits.push(Edit {
            start: lo,
            removed: String::new(),
            inserted: text.to_string(),
        });
        self.caret = advance(lo, text);
        self.anchor = None;
        self.finish_edit(caret_before, None, edits);
    }

    // ---- line operations (familiar-editor style) ----

    /// Duplicate the caret line below itself; the caret follows the copy.
    pub fn duplicate_line(&mut self) {
        let line = self.caret.line.min(self.buffer.line_count() - 1);
        let col = self.caret.col;
        let text = self.buffer.line(line).to_string();
        let end = self.buffer.line_end(line);
        self.set_caret(end, false);
        self.insert(&format!("\n{text}"));
        self.caret = Pos::new(line + 1, col.min(self.buffer.line_len(line + 1)));
        self.mergeable = false;
    }

    /// Delete the caret line (or every line touched by the selection).
    pub fn delete_lines(&mut self) {
        let last = self.buffer.line_count() - 1;
        let (start, end) = match self.selection_range() {
            Some((lo, hi)) => {
                // A selection ending at column 0 does not include that line.
                let end_line = if hi.col == 0 && hi.line > lo.line {
                    hi.line
                } else {
                    hi.line + 1
                };
                if end_line <= last {
                    (Pos::new(lo.line, 0), Pos::new(end_line, 0))
                } else if lo.line > 0 {
                    (
                        Pos::new(lo.line - 1, self.buffer.line_len(lo.line - 1)),
                        self.buffer.doc_end(),
                    )
                } else {
                    (Pos::new(0, 0), self.buffer.doc_end())
                }
            }
            None => {
                let line = self.caret.line.min(last);
                if line < last {
                    (Pos::new(line, 0), Pos::new(line + 1, 0))
                } else if line > 0 {
                    (
                        Pos::new(line - 1, self.buffer.line_len(line - 1)),
                        self.buffer.doc_end(),
                    )
                } else {
                    (Pos::new(0, 0), self.buffer.doc_end())
                }
            }
        };
        self.replace_range(start, end, "");
        let line = start.line.min(self.buffer.line_count() - 1);
        self.caret = Pos::new(line, 0);
        self.anchor = None;
        self.mergeable = false;
    }

    /// Move the caret line up or down by one.
    pub fn move_line(&mut self, up: bool) {
        let line = self.caret.line.min(self.buffer.line_count() - 1);
        let col = self.caret.col;
        let target = if up {
            line.checked_sub(1)
        } else if line + 1 < self.buffer.line_count() {
            Some(line + 1)
        } else {
            None
        };
        let Some(target) = target else { return };
        let (a, b) = (line.min(target), line.max(target));
        let a_text = self.buffer.line(a).to_string();
        let b_text = self.buffer.line(b).to_string();
        let lo = Pos::new(a, 0);
        let hi = self.buffer.line_end(b);
        self.replace_range(lo, hi, &format!("{b_text}\n{a_text}"));
        self.caret = Pos::new(target, col.min(self.buffer.line_len(target)));
        self.mergeable = false;
    }

    /// Upper-case / lower-case / invert-case the selection or the
    /// current word.
    pub fn transform_case(&mut self, mode: CaseMode) {
        let (lo, hi) = match self.selection_range() {
            Some(r) => r,
            None => self.buffer.word_span(self.caret),
        };
        if lo == hi {
            return;
        }
        let src = self.buffer.slice(lo, hi);
        let out: String = match mode {
            CaseMode::Upper => src.to_uppercase(),
            CaseMode::Lower => src.to_lowercase(),
            CaseMode::Swap => src
                .chars()
                .map(|c| {
                    if c.is_lowercase() {
                        c.to_uppercase().next().unwrap_or(c)
                    } else if c.is_uppercase() {
                        c.to_lowercase().next().unwrap_or(c)
                    } else {
                        c
                    }
                })
                .collect(),
        };
        self.replace_range(lo, hi, &out);
        self.anchor = Some(lo);
        self.caret = advance(lo, &out);
        self.mergeable = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseMode {
    Upper,
    Lower,
    Swap,
}

/// Byte-aware helper re-exported for frontends doing their own rendering.
pub fn col_to_byte(line: &str, col: usize) -> usize {
    byte_of(line, col)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Document {
        Document::from_text("t", text, None)
    }

    #[test]
    fn typing_and_undo_group() {
        let mut d = doc("ab");
        d.set_caret(Pos::new(0, 2), false);
        d.insert("c");
        d.insert("d");
        d.insert("e");
        assert_eq!(d.text(), "abcde");
        assert!(d.undo());
        assert_eq!(d.text(), "ab");
        assert!(d.redo());
        assert_eq!(d.text(), "abcde");
        d.undo();
        d.undo();
        assert_eq!(d.text(), "ab");
    }

    #[test]
    fn caret_move_breaks_group() {
        let mut d = doc("");
        d.insert("a");
        d.move_caret(Movement::Left, false, 10);
        d.insert("X");
        assert_eq!(d.text(), "Xa");
        d.undo();
        assert_eq!(d.text(), "a");
        d.undo();
        assert_eq!(d.text(), "");
    }

    #[test]
    fn backspace_group() {
        let mut d = doc("abcd");
        d.set_caret(Pos::new(0, 4), false);
        d.backspace();
        d.backspace();
        assert_eq!(d.text(), "ab");
        d.undo();
        assert_eq!(d.text(), "abcd");
    }

    #[test]
    fn selection_replace_is_one_step() {
        let mut d = doc("hello world");
        d.select_word_at(Pos::new(0, 7));
        d.insert("there");
        assert_eq!(d.text(), "hello there");
        d.undo();
        assert_eq!(d.text(), "hello world");
    }

    #[test]
    fn multiline_undo() {
        let mut d = doc("one\ntwo\nthree");
        d.set_caret(Pos::new(1, 2), false);
        d.newline();
        assert_eq!(d.text(), "one\ntw\no\nthree");
        d.undo();
        assert_eq!(d.text(), "one\ntwo\nthree");
        d.redo();
        assert_eq!(d.text(), "one\ntw\no\nthree");
    }

    #[test]
    fn line_ending_roundtrip() {
        let text = "a\r\nb\r\nc";
        let le = LineEnding::detect(text);
        assert_eq!(le, LineEnding::Crlf);
        let mut d = doc(text);
        assert_eq!(d.text(), "a\nb\nc");
        assert_eq!(d.text_with_line_ending(), text);
        d.set_caret(d.buffer.doc_end(), false);
        d.insert("!");
        assert_eq!(d.text_with_line_ending(), "a\r\nb\r\nc!");
        assert_eq!(le.apply(&d.text()), d.text_with_line_ending());
    }

    #[test]
    fn vertical_keeps_goal_column() {
        let mut d = doc("abcdef\nab\nabcdef");
        d.set_caret(Pos::new(0, 5), false);
        d.move_caret(Movement::Down, false, 10);
        assert_eq!(d.caret, Pos::new(1, 2));
        d.move_caret(Movement::Down, false, 10);
        assert_eq!(d.caret, Pos::new(2, 5));
    }

    #[test]
    fn smart_home() {
        let mut d = doc("    indented");
        d.set_caret(Pos::new(0, 8), false);
        d.move_caret(Movement::Home, false, 10);
        assert_eq!(d.caret, Pos::new(0, 4));
        d.move_caret(Movement::Home, false, 10);
        assert_eq!(d.caret, Pos::new(0, 0));
    }

    #[test]
    fn shift_selection_extend() {
        let mut d = doc("abcdef");
        d.set_caret(Pos::new(0, 2), false);
        d.move_caret(Movement::Right, true, 10);
        d.move_caret(Movement::Right, true, 10);
        assert_eq!(d.selection_range(), Some((Pos::new(0, 2), Pos::new(0, 4))));
        assert_eq!(d.selected_text().unwrap(), "cd");
        d.move_caret(Movement::Left, false, 10);
        assert_eq!(d.caret, Pos::new(0, 2));
        assert_eq!(d.selection_range(), None);
    }

    #[test]
    fn undo_restores_selection() {
        let mut d = doc("abcdef");
        d.set_caret(Pos::new(0, 1), false);
        d.move_caret(Movement::Right, true, 10);
        d.insert("X");
        assert_eq!(d.text(), "aXcdef");
        d.undo();
        assert_eq!(d.text(), "abcdef");
        assert_eq!(d.selection_range(), Some((Pos::new(0, 1), Pos::new(0, 2))));
    }

    #[test]
    fn duplicate_line_op() {
        let mut d = doc("one\ntwo\nthree");
        d.set_caret(Pos::new(1, 1), false);
        d.duplicate_line();
        assert_eq!(d.text(), "one\ntwo\ntwo\nthree");
        assert_eq!(d.caret, Pos::new(2, 1));
        d.undo();
        assert_eq!(d.text(), "one\ntwo\nthree");
    }

    #[test]
    fn duplicate_last_line_without_newline() {
        let mut d = doc("a\nb");
        d.set_caret(Pos::new(1, 0), false);
        d.duplicate_line();
        assert_eq!(d.text(), "a\nb\nb");
        assert_eq!(d.caret.line, 2);
    }

    #[test]
    fn delete_line_op() {
        let mut d = doc("one\ntwo\nthree");
        d.set_caret(Pos::new(1, 2), false);
        d.delete_lines();
        assert_eq!(d.text(), "one\nthree");
        assert_eq!(d.caret, Pos::new(1, 0));
        d.delete_lines();
        assert_eq!(d.text(), "one");
        d.delete_lines();
        assert_eq!(d.text(), "");
        d.undo();
        assert_eq!(d.text(), "one");
    }

    #[test]
    fn delete_selected_lines() {
        let mut d = doc("a\nb\nc\nd");
        d.set_caret(Pos::new(1, 0), false);
        d.set_caret(Pos::new(2, 5), true);
        d.delete_lines();
        assert_eq!(d.text(), "a\nd");
    }

    #[test]
    fn move_line_op() {
        let mut d = doc("a\nb\nc");
        d.set_caret(Pos::new(1, 1), false);
        d.move_line(true);
        assert_eq!(d.text(), "b\na\nc");
        assert_eq!(d.caret, Pos::new(0, 1));
        d.move_line(false);
        assert_eq!(d.text(), "a\nb\nc");
        assert_eq!(d.caret, Pos::new(1, 1));
        // No-op at the edges.
        d.move_line(true);
        d.move_line(true);
        assert_eq!(d.text(), "b\na\nc");
    }

    #[test]
    fn case_transforms() {
        let mut d = doc("Hello World");
        d.set_caret(Pos::new(0, 7), false);
        d.transform_case(CaseMode::Upper);
        assert_eq!(d.text(), "Hello WORLD");
        assert_eq!(d.selected_text().unwrap(), "WORLD");
        d.transform_case(CaseMode::Lower);
        assert_eq!(d.text(), "Hello world");
        d.transform_case(CaseMode::Swap);
        // Swapping the selected lowercase word yields all caps.
        assert_eq!(d.text(), "Hello WORLD");
    }
}
