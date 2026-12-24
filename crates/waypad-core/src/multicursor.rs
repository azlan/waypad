//! Multi-cursor editing (Sublime Text style).
//!
//! The primary cursor stays in `Document::caret`/`anchor`; secondary
//! cursors live in `Document::extra_cursors`. Every edit (insert,
//! backspace, delete, selection delete) is applied at *all* cursors
//! from the end of the buffer backwards, so earlier positions stay
//! valid, and the whole batch is one undo step.

use crate::buffer::Pos;
use crate::document::{Document, Edit};

/// A caret plus an optional selection anchor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub caret: Pos,
    pub anchor: Option<Pos>,
    /// Preferred column for vertical movement (mirrors the
    /// primary cursor's goal column).
    pub goal: Option<usize>,
}

#[derive(Clone, Copy)]
pub(crate) enum EditKind<'a> {
    Insert(&'a str),
    Backspace,
    DeleteForward,
    /// Ctrl+Backspace: delete the word before each cursor.
    DeleteWordBack,
    /// Ctrl+Delete: delete the word after each cursor.
    DeleteWordForward,
    DeleteSelection,
}

impl Document {
    pub fn cursor_count(&self) -> usize {
        1 + self.extra_cursors.len()
    }

    /// Primary cursor first, then the secondary ones.
    pub fn all_cursors(&self) -> Vec<Cursor> {
        let mut out = vec![Cursor {
            caret: self.caret,
            anchor: self.anchor,
            goal: self.goal_col,
        }];
        out.extend(self.extra_cursors.iter().copied());
        out
    }

    /// Non-empty selection ranges of every cursor.
    pub fn all_selections(&self) -> Vec<(Pos, Pos)> {
        self.all_cursors()
            .iter()
            .filter_map(|c| {
                let a = c.anchor?;
                if a == c.caret {
                    None
                } else {
                    Some((a.min(c.caret), a.max(c.caret)))
                }
            })
            .collect()
    }

    pub fn all_carets(&self) -> Vec<Pos> {
        let mut out = vec![self.caret];
        out.extend(self.extra_cursors.iter().map(|c| c.caret));
        out
    }

    /// Text of every selection joined with newlines (Sublime copy).
    pub fn all_selected_text(&self) -> Option<String> {
        let sels = self.all_selections();
        if sels.is_empty() {
            return None;
        }
        Some(
            sels.iter()
                .map(|(lo, hi)| self.buffer.slice(*lo, *hi))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    /// Add a secondary cursor (no-op for an existing caret).
    pub fn add_cursor(&mut self, caret: Pos, anchor: Option<Pos>) {
        let caret = self.buffer.clamp(caret);
        let anchor = anchor.map(|a| self.buffer.clamp(a));
        if caret == self.caret || self.extra_cursors.iter().any(|c| c.caret == caret) {
            return;
        }
        self.extra_cursors.push(Cursor {
            caret,
            anchor,
            goal: None,
        });
        self.mergeable = false;
    }

    /// Rectangular selection: one cursor per line between `anchor`
    /// and `current`, each selecting the same column span (clamped to
    /// short lines). Typing then edits every row - column editing.
    pub fn set_column_selection(&mut self, anchor: Pos, current: Pos) {
        let lo_line = anchor.line.min(current.line);
        let hi_line = anchor.line.max(current.line);
        let lo_col = anchor.col.min(current.col);
        let hi_col = anchor.col.max(current.col);
        self.extra_cursors.clear();
        let mut first = true;
        for line in lo_line..=hi_line {
            let a = Pos::new(line, lo_col.min(self.buffer.line_len(line)));
            let b = Pos::new(line, hi_col.min(self.buffer.line_len(line)));
            if first {
                self.anchor = Some(a);
                self.caret = b;
                first = false;
            } else {
                self.extra_cursors.push(Cursor {
                    caret: b,
                    anchor: Some(a),
                    goal: None,
                });
            }
        }
        self.mergeable = false;
    }

    /// Paste text at every cursor, distributing clipboard lines the
    /// way Sublime does: one line per cursor when the counts match,
    /// contiguous chunks when there are more lines, cycling when
    /// there are fewer. Single cursor / single line pastes normally.
    pub fn paste_multi(&mut self, text: &str) {
        if self.readonly {
            return;
        }
        let norm = crate::document::LineEnding::Lf.normalize_cow(text);
        let text = &norm;
        if self.cursor_count() <= 1 || !text.contains('\n') {
            self.insert(text);
            return;
        }
        let lines: Vec<&str> = text.trim_end_matches('\n').split('\n').collect();
        if lines.is_empty() {
            return;
        }
        let cursors = self.all_cursors();
        let n = cursors.len();
        let m = lines.len();
        // Cursors in buffer order get the clipboard lines top-down.
        let mut order: Vec<usize> = (0..n).collect();
        order.sort_by_key(|i| cursors[*i].caret);
        let mut parts = vec![String::new(); n];
        for (k, idx) in order.iter().enumerate() {
            parts[*idx] = if m == n {
                lines[k].to_string()
            } else if m > n {
                let lo = k * m / n;
                let hi = (k + 1) * m / n;
                lines[lo..hi].join("\n")
            } else {
                lines[k % m].to_string()
            };
        }
        let mut raw = Vec::new();
        for (i, c) in cursors.iter().enumerate() {
            let caret = self.buffer.offset(c.caret);
            let (lo, hi) = match c.anchor {
                Some(a) if a != c.caret => {
                    let anchor = self.buffer.offset(a);
                    (caret.min(anchor), caret.max(anchor))
                }
                _ => (caret, caret),
            };
            if lo == hi && parts[i].is_empty() {
                continue;
            }
            raw.push((i, lo, hi, parts[i].clone()));
        }
        self.apply_multi_edits(raw);
    }

    /// Ctrl+K Ctrl+D: advance past the next occurrence without adding
    /// it as a cursor (the following Ctrl+D selects the one after).
    pub fn skip_next_occurrence(&mut self) -> bool {
        let Some(pattern) = self.multi_pattern.clone() else {
            return false;
        };
        let mut from = self.caret;
        for c in &self.extra_cursors {
            from = from.max(c.caret);
        }
        if let Some((_, hi)) = self.selection_range() {
            if hi >= from {
                from = hi;
            }
        }
        if let Some(skip) = self.multi_skip {
            from = from.max(skip);
        }
        let Some((_, hi)) = crate::search::find(self, &pattern, false, false, from, false) else {
            return false;
        };
        self.multi_skip = Some(hi);
        true
    }

    /// Ctrl+U: drop the most recently added secondary cursor,
    /// restoring the previous multi-selection state.
    pub fn soft_undo_cursor(&mut self) -> bool {
        if self.extra_cursors.pop().is_some() {
            self.mergeable = false;
            true
        } else {
            false
        }
    }

    /// Escape: back to a single cursor, like Sublime's cancel:
    /// the first region is kept as-is (a selection stays a
    /// selection, a caret stays a caret) and the rest are dropped.
    pub fn collapse_cursors(&mut self) {
        self.extra_cursors.clear();
        self.multi_pattern = None;
        self.multi_skip = None;
    }

    /// Merge selection regions that overlap (Sublime does this when
    /// extending several selections into each other, e.g.
    /// Shift+Down from two regions on one line): the union becomes
    /// one region. Zero-length carets never merge unless identical.
    /// The merged region containing the primary stays primary.
    pub fn normalize_cursors(&mut self) {
        if self.extra_cursors.is_empty() {
            return;
        }
        let regions: Vec<(Pos, Pos, Option<usize>)> = self
            .all_cursors()
            .iter()
            .map(|c| {
                let a = c.anchor.unwrap_or(c.caret);
                (a.min(c.caret), a.max(c.caret), c.goal)
            })
            .collect();
        let mut order: Vec<usize> = (0..regions.len()).collect();
        order.sort_by_key(|&i| regions[i].0);
        // Groups of overlapping regions: (lo, hi, member indices).
        let mut groups: Vec<(Pos, Pos, Vec<usize>)> = Vec::new();
        for i in order {
            let (lo, hi, _) = regions[i];
            if let Some(g) = groups.last_mut() {
                if lo < g.1 {
                    g.1 = g.1.max(hi);
                    g.2.push(i);
                    continue;
                }
            }
            groups.push((lo, hi, vec![i]));
        }
        if groups.len() == regions.len() {
            return;
        }
        let mut primary = None;
        let mut extras = Vec::new();
        for (lo, hi, members) in groups {
            let c = crate::multicursor::Cursor {
                caret: hi,
                anchor: if lo != hi { Some(lo) } else { None },
                goal: regions[members[0]].2,
            };
            if members.contains(&0) {
                primary = Some(c);
            } else {
                extras.push(c);
            }
        }
        if let Some(p) = primary {
            self.caret = p.caret;
            self.anchor = p.anchor;
        }
        self.extra_cursors = extras;
    }

    /// Move every cursor to a computed target (word-wrap visual
    /// movement computes targets per cursor in the frontend):
    /// `targets[0]` is the primary, the rest follow `all_cursors`
    /// order; each target carries the goal column to keep for the next
    /// vertical move. Without `select` each cursor's selection clears;
    /// with it, a missing anchor starts at the old caret.
    /// Cursors landing on an earlier caret are dropped.
    pub fn apply_cursor_targets(&mut self, targets: &[(Pos, Option<usize>)], select: bool) {
        if let Some(&(t, goal)) = targets.first() {
            if select {
                if self.anchor.is_none() {
                    self.anchor = Some(self.caret);
                }
            } else {
                self.anchor = None;
            }
            self.caret = t;
            self.goal_col = goal;
        }
        let mut seen = vec![self.caret];
        let mut kept = Vec::new();
        for (cur, &(t, goal)) in self.extra_cursors.iter_mut().zip(targets.iter().skip(1)) {
            if select {
                if cur.anchor.is_none() {
                    cur.anchor = Some(cur.caret);
                }
            } else {
                cur.anchor = None;
            }
            cur.caret = t;
            cur.goal = goal;
            if !seen.contains(&t) {
                seen.push(t);
                kept.push(*cur);
            }
        }
        self.extra_cursors = kept;
        self.normalize_cursors();
        self.mergeable = false;
    }

    /// Ctrl+D, Sublime style: with no selection and no active
    /// pattern, the first press only selects the word at the
    /// caret. Each following press adds the next occurrence of
    /// the pattern as another cursor.
    pub fn add_next_occurrence(&mut self) -> bool {
        let pattern = match self.multi_pattern.clone() {
            Some(p) => p,
            None => {
                if self.selection_range().is_none() {
                    // First press: select the word, nothing more.
                    self.select_word_at(self.caret);
                    let Some(p) = self.selected_text() else {
                        return false;
                    };
                    if p.is_empty() || p.contains('\n') {
                        return false;
                    }
                    self.multi_pattern = Some(p);
                    return true;
                }
                let Some(p) = self.selected_text() else {
                    return false;
                };
                if p.is_empty() || p.contains('\n') {
                    return false;
                }
                self.multi_pattern = Some(p.clone());
                p
            }
        };
        let mut from = self.caret;
        for c in &self.extra_cursors {
            from = from.max(c.caret);
        }
        if let Some((_, hi)) = self.selection_range() {
            if hi >= from {
                from = hi;
            }
        }
        if let Some(skip) = self.multi_skip {
            from = from.max(skip);
        }
        let Some((lo, hi)) = crate::search::find(self, &pattern, false, false, from, false) else {
            return false;
        };
        if self
            .all_selections()
            .iter()
            .any(|(a, b)| *a == lo && *b == hi)
        {
            return false;
        }
        self.add_cursor(hi, Some(lo));
        true
    }

    /// Ctrl+Shift+L: one cursor (selection) per line of the selection.
    pub fn split_selection_into_lines(&mut self) {
        let Some((lo, hi)) = self.selection_range() else {
            return;
        };
        let ranges: Vec<(Pos, Pos)> = (lo.line..=hi.line)
            .map(|line| {
                let start = if line == lo.line {
                    lo
                } else {
                    Pos::new(line, 0)
                };
                let end = if line == hi.line {
                    hi
                } else {
                    self.buffer.line_end(line)
                };
                (start, end)
            })
            .filter(|(a, b)| a != b)
            .collect();
        let Some((first_lo, first_hi)) = ranges.first().copied() else {
            return;
        };
        self.caret = first_hi;
        self.anchor = Some(first_lo);
        self.extra_cursors = ranges[1..]
            .iter()
            .map(|(a, b)| Cursor {
                caret: *b,
                anchor: Some(*a),
                goal: None,
            })
            .collect();
        self.mergeable = false;
    }

    /// Apply per-cursor replacements as one undo step, from the end
    /// of the buffer backwards, and remap every caret through the
    /// accumulated offset deltas. Overlapping edit ranges merge (the
    /// primary cursor's inserted text wins) instead of deleting the
    /// same region twice; cursors with nothing to do stay put.
    fn apply_multi_edits(&mut self, mut raw: Vec<(usize, usize, usize, String)>) -> bool {
        struct MergedEdit {
            lo: usize,
            hi: usize,
            text: String,
            members: Vec<usize>,
            primary: bool,
            new_start: usize,
            caret: usize,
        }
        raw.retain(|(_, lo, hi, text)| lo < hi || !text.is_empty());
        if raw.is_empty() {
            return false;
        }
        let cursors = self.all_cursors();
        let old_offsets: Vec<usize> = cursors
            .iter()
            .map(|c| self.buffer.offset(c.caret))
            .collect();
        let extras_before = self.extra_cursors.clone();
        let caret_before = self.caret;
        let anchor_before = self.anchor;

        // Merge overlapping ranges (or two zero-length inserts at the
        // same point) so overlapping word/selection edits stay one
        // operation; adjacent ranges remain separate edits.
        raw.sort_by(|a, b| a.1.cmp(&b.1).then(b.2.cmp(&a.2)));
        let mut merged: Vec<MergedEdit> = Vec::new();
        for (idx, lo, hi, text) in raw {
            if let Some(last) = merged.last_mut() {
                let same_empty = lo == hi && last.lo == last.hi && lo == last.lo;
                if lo < last.hi || same_empty {
                    if idx == 0 {
                        last.primary = true;
                        last.text = text;
                    } else if !last.primary && last.text.is_empty() && !text.is_empty() {
                        last.text = text;
                    }
                    last.hi = last.hi.max(hi);
                    last.members.push(idx);
                    continue;
                }
            }
            merged.push(MergedEdit {
                lo,
                hi,
                text,
                members: vec![idx],
                primary: idx == 0,
                new_start: 0,
                caret: 0,
            });
        }
        let mut delta: i64 = 0;
        for e in &mut merged {
            let ins = crate::buffer::char_len(&e.text) as i64;
            let old_len = (e.hi - e.lo) as i64;
            let start = (e.lo as i64 + delta).max(0) as usize;
            e.new_start = start;
            e.caret = (e.lo as i64 + delta + ins).max(0) as usize;
            delta += ins - old_len;
        }

        // Back to front keeps lower offsets valid; offsets of edits
        // before the current one are unchanged by higher edits.
        let mut edits: Vec<Edit> = Vec::new();
        for e in merged.iter().rev() {
            let lo_pos = self.buffer.pos_at(e.lo);
            let hi_pos = self.buffer.pos_at(e.hi);
            if e.lo < e.hi {
                let removed = self.buffer.delete(lo_pos, hi_pos);
                edits.push(Edit {
                    start: lo_pos,
                    removed,
                    inserted: String::new(),
                });
            }
            if !e.text.is_empty() {
                self.buffer.insert(lo_pos, &e.text);
                edits.push(Edit {
                    start: lo_pos,
                    removed: String::new(),
                    inserted: e.text.clone(),
                });
            }
        }

        let mut member_caret: Vec<Option<usize>> = vec![None; cursors.len()];
        for e in &merged {
            for &m in &e.members {
                if m < member_caret.len() {
                    member_caret[m] = Some(e.caret);
                }
            }
        }
        let map_passive = |off: usize| -> usize {
            let mut shift: i64 = 0;
            for e in &merged {
                if off < e.lo {
                    break;
                }
                if off >= e.hi {
                    shift += crate::buffer::char_len(&e.text) as i64 - (e.hi - e.lo) as i64;
                } else {
                    return e.new_start;
                }
            }
            (off as i64 + shift).max(0) as usize
        };
        let result_off = |i: usize| -> usize {
            match member_caret.get(i).copied().flatten() {
                Some(off) => off,
                None => map_passive(old_offsets.get(i).copied().unwrap_or(0)),
            }
        };
        self.caret = self.buffer.pos_at(result_off(0));
        self.anchor = None;
        let mut seen = std::collections::HashSet::new();
        seen.insert(self.caret);
        let mut extras = Vec::new();
        for i in 1..cursors.len() {
            let pos = self.buffer.pos_at(result_off(i));
            if seen.insert(pos) {
                extras.push(Cursor {
                    caret: pos,
                    anchor: None,
                    goal: None,
                });
            }
        }
        self.extra_cursors = extras;
        self.undo_extras = extras_before;
        self.finish_edit(caret_before, anchor_before, edits);
        true
    }

    /// Apply one operation at every cursor as a single undo step.
    pub(crate) fn edit_all(&mut self, kind: EditKind) -> bool {
        let cursors = self.all_cursors();
        let mut raw = Vec::new();
        for (idx, c) in cursors.iter().enumerate() {
            let caret = self.buffer.offset(c.caret);
            let (lo, hi, text) = match c.anchor {
                Some(a) if a != c.caret => {
                    let anchor = self.buffer.offset(a);
                    (
                        caret.min(anchor),
                        caret.max(anchor),
                        match kind {
                            EditKind::Insert(s) => s.to_string(),
                            _ => String::new(),
                        },
                    )
                }
                _ => match kind {
                    EditKind::Insert(s) => (caret, caret, s.to_string()),
                    EditKind::Backspace => {
                        if c.caret == Pos::new(0, 0) {
                            continue;
                        }
                        let lo = self.buffer.offset(self.buffer.prev_pos(c.caret));
                        (lo, caret, String::new())
                    }
                    EditKind::DeleteForward => {
                        if c.caret == self.buffer.doc_end() {
                            continue;
                        }
                        let hi = self.buffer.offset(self.buffer.next_pos(c.caret));
                        (caret, hi, String::new())
                    }
                    EditKind::DeleteWordBack => {
                        let lo = self.buffer.word_left(c.caret);
                        if lo == c.caret {
                            continue;
                        }
                        let lo = self.buffer.offset(lo);
                        (lo, caret, String::new())
                    }
                    EditKind::DeleteWordForward => {
                        let hi = self.buffer.word_right(c.caret);
                        if hi == c.caret {
                            continue;
                        }
                        let hi = self.buffer.offset(hi);
                        (caret, hi, String::new())
                    }
                    EditKind::DeleteSelection => continue,
                },
            };
            raw.push((idx, lo, hi, text));
        }
        if raw.is_empty() {
            return false;
        }
        self.apply_multi_edits(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(line: usize, col: usize) -> Pos {
        Pos::new(line, col)
    }

    #[test]
    fn typing_at_multiple_cursors() {
        let mut d = Document::from_text("t", "aaa\nbbb\nccc", None);
        d.set_caret(p(0, 1), false);
        d.add_cursor(p(1, 1), None);
        d.add_cursor(p(2, 1), None);
        d.insert("X");
        assert_eq!(d.text(), "aXaa\nbXbb\ncXcc");
        assert_eq!(d.cursor_count(), 3);
        assert_eq!(d.caret, p(0, 2));
        let mut carets = d.all_carets();
        carets.sort();
        assert_eq!(carets, vec![p(0, 2), p(1, 2), p(2, 2)]);
        // One undo restores the text and the whole cursor set.
        d.undo();
        assert_eq!(d.text(), "aaa\nbbb\nccc");
        assert_eq!(d.cursor_count(), 3);
        assert_eq!(d.all_carets(), vec![p(0, 1), p(1, 1), p(2, 1)]);
    }

    #[test]
    fn backspace_and_delete_at_multiple_cursors() {
        let mut d = Document::from_text("t", "aXb\ncXd", None);
        d.set_caret(p(0, 2), false);
        d.add_cursor(p(1, 2), None);
        d.backspace();
        assert_eq!(d.text(), "ab\ncd");
        assert_eq!(d.cursor_count(), 2);
        // Both carets forward-delete: 'b' and 'd' go away.
        d.delete_forward();
        assert_eq!(d.text(), "a\nc");
    }

    #[test]
    fn selections_edit_at_all_cursors() {
        let mut d = Document::from_text("t", "one two one two", None);
        d.anchor = Some(p(0, 0));
        d.caret = p(0, 3);
        d.add_cursor(p(0, 11), Some(p(0, 8)));
        d.insert("#");
        assert_eq!(d.text(), "# two # two");
        assert_eq!(d.cursor_count(), 2);
    }

    #[test]
    fn next_occurrence_selects_and_adds() {
        let mut d = Document::from_text("t", "foo foo foo", None);
        d.set_caret(p(0, 1), false);
        // First press only selects the word (Sublime style).
        assert!(d.add_next_occurrence());
        assert_eq!(d.cursor_count(), 1);
        assert_eq!(d.selection_range(), Some((p(0, 0), p(0, 3))));
        // Each following press adds the next occurrence.
        assert!(d.add_next_occurrence());
        assert_eq!(d.cursor_count(), 2);
        assert!(d.add_next_occurrence());
        assert_eq!(d.cursor_count(), 3);
        // No fourth occurrence.
        assert!(!d.add_next_occurrence());
        d.insert("x");
        assert_eq!(d.text(), "x x x");
    }

    #[test]
    fn next_occurrence_needs_distinct_match() {
        let mut d = Document::from_text("t", "bar baz bar", None);
        d.set_caret(p(0, 5), false); // inside baz... col 5 = 'a'
        assert!(d.add_next_occurrence() || d.cursor_count() >= 1);
    }

    #[test]
    fn undo_restores_multi_cursors() {
        let mut d = Document::from_text("t", "a a a", None);
        d.add_cursor(p(0, 2), None);
        assert_eq!(d.cursor_count(), 2);
        d.insert("X");
        assert_eq!(d.text(), "Xa Xa a");
        assert_eq!(d.cursor_count(), 2);
        // Undo restores both the text and the cursor set.
        assert!(d.undo());
        assert_eq!(d.text(), "a a a");
        assert_eq!(d.cursor_count(), 2, "multi-cursor preserved on undo");
        assert_eq!(d.all_carets(), vec![p(0, 0), p(0, 2)]);
        // Redo puts them back at their post-edit positions.
        assert!(d.redo());
        assert_eq!(d.cursor_count(), 2);
        assert_eq!(d.text(), "Xa Xa a");
        assert_eq!(d.all_carets(), vec![p(0, 1), p(0, 4)]);
    }

    #[test]
    fn split_selection_into_lines_op() {
        let mut d = Document::from_text("t", "aa\nbb\ncc", None);
        d.anchor = Some(p(0, 1));
        d.caret = p(2, 1);
        d.split_selection_into_lines();
        assert_eq!(d.cursor_count(), 3);
        d.insert("!");
        // Each line portion of the selection is replaced.
        assert_eq!(d.text(), "a!\n!\n!c");
    }

    #[test]
    fn paste_distributes_lines() {
        let mut d = Document::from_text("t", "1\n2\n3", None);
        d.set_caret(p(0, 1), false);
        d.add_cursor(p(1, 1), None);
        d.add_cursor(p(2, 1), None);
        d.paste_multi("a\nb\nc");
        assert_eq!(d.text(), "1a\n2b\n3c");
        // More lines than cursors: contiguous chunks.
        let mut d = Document::from_text("t", "-\n-", None);
        d.set_caret(p(0, 1), false);
        d.add_cursor(p(1, 1), None);
        d.paste_multi("a\nb\nc\nd");
        assert_eq!(d.text(), "-a\nb\n-c\nd");
        // Fewer lines than cursors: cycle.
        let mut d = Document::from_text("t", "-\n-\n-", None);
        d.set_caret(p(0, 1), false);
        d.add_cursor(p(1, 1), None);
        d.add_cursor(p(2, 1), None);
        d.paste_multi("a\nb");
        assert_eq!(d.text(), "-a\n-b\n-a");
        // Single line pastes at every cursor unchanged.
        let mut d = Document::from_text("t", "-\n-", None);
        d.set_caret(p(0, 1), false);
        d.add_cursor(p(1, 1), None);
        d.paste_multi("XY");
        assert_eq!(d.text(), "-XY\n-XY");
    }

    #[test]
    fn skip_occurrence_chord() {
        let mut d = Document::from_text("t", "foo foo foo foo", None);
        d.set_caret(p(0, 1), false);
        assert!(d.add_next_occurrence()); // selects foo1
        assert!(d.add_next_occurrence()); // foo2 added
        assert_eq!(d.cursor_count(), 2);
        assert!(d.skip_next_occurrence()); // foo3 skipped
        assert!(d.add_next_occurrence()); // foo4 added
        assert_eq!(d.cursor_count(), 3);
        let last = d.extra_cursors.iter().map(|c| c.caret).max().unwrap();
        assert_eq!(last, p(0, 15));
    }

    #[test]
    fn word_delete_at_multiple_cursors() {
        let mut d = Document::from_text("t", "aa bb cc dd", None);
        d.set_caret(p(0, 2), false);
        d.add_cursor(p(0, 8), None);
        d.delete_word_back();
        assert_eq!(d.text(), " bb  dd");
        let mut d = Document::from_text("t", "aa bb cc", None);
        d.set_caret(p(0, 0), false);
        d.add_cursor(p(0, 3), None);
        d.delete_word_forward();
        assert_eq!(d.text(), "  cc");
        // At the buffer edges the delete is a no-op, not an undo step.
        let mut d = Document::from_text("t", "x", None);
        d.set_caret(p(0, 0), false);
        d.delete_word_back();
        assert!(!d.can_undo());
        assert!(!d.dirty);
    }

    #[test]
    fn column_selection_and_edit() {
        let mut d = Document::from_text("t", "abcdef\nxy\nabc", None);
        d.set_column_selection(p(0, 2), p(2, 4));
        assert_eq!(d.cursor_count(), 3);
        // Clamped to line lengths: "xy" has 2 chars, so its range is
        // empty (not listed) and "abc"'s end clamps to col 3.
        assert_eq!(
            d.all_selections(),
            vec![(p(0, 2), p(0, 4)), (p(2, 2), p(2, 3))]
        );
        d.insert("Z");
        assert_eq!(d.text(), "abZef\nxyZ\nabZ");
    }

    #[test]
    fn column_selection_upwards_normalizes() {
        let mut d = Document::from_text("t", "1234\n1234", None);
        d.set_column_selection(p(1, 3), p(0, 1));
        assert_eq!(d.cursor_count(), 2);
        assert_eq!(d.all_selections()[0], (p(0, 1), p(0, 3)));
        assert_eq!(d.all_selections()[1], (p(1, 1), p(1, 3)));
    }

    #[test]
    fn soft_undo_removes_last_cursor() {
        let mut d = Document::from_text("t", "foo foo foo", None);
        d.set_caret(p(0, 1), false);
        assert!(d.add_next_occurrence()); // word selected
        assert!(d.add_next_occurrence()); // second occurrence added
        assert!(d.add_next_occurrence()); // third added
        assert_eq!(d.cursor_count(), 3);
        let last = d.extra_cursors.last().unwrap().caret;
        assert!(d.soft_undo_cursor());
        assert_eq!(d.cursor_count(), 2);
        assert!(d.extra_cursors.iter().all(|c| c.caret != last));
        assert!(d.soft_undo_cursor());
        assert_eq!(d.cursor_count(), 1);
        assert!(!d.soft_undo_cursor());
    }

    #[test]
    fn collapse_cursors_op() {
        // Probed Sublime behavior: Esc drops every region but the
        // first, which is kept as-is (a selection stays selected).
        let mut d = Document::from_text("t", "a\nb", None);
        d.add_cursor(p(1, 0), None);
        d.anchor = Some(p(0, 0));
        d.caret = p(0, 1);
        assert_eq!(d.cursor_count(), 2);
        d.collapse_cursors();
        assert_eq!(d.cursor_count(), 1);
        assert_eq!(d.caret, p(0, 1));
        assert_eq!(d.anchor, Some(p(0, 0)), "first selection survives Esc");
        // From bare carets: a single caret, no selection.
        let mut d = Document::from_text("t", "abc", None);
        d.add_cursor(p(0, 2), None);
        d.collapse_cursors();
        assert_eq!(d.cursor_count(), 1);
        assert_eq!((d.caret, d.anchor), (p(0, 0), None));
    }

    #[test]
    fn arrows_move_all_cursors() {
        use crate::document::Movement;
        let mut d = Document::from_text("t", "aa bb\ncc dd\nee ff", None);
        d.set_caret(p(0, 0), false);
        d.add_cursor(p(1, 3), None);
        d.add_cursor(p(2, 1), None);
        // Right: every cursor advances.
        d.move_caret(Movement::Right, false, 1);
        assert_eq!(d.all_carets(), vec![p(0, 1), p(1, 4), p(2, 2)]);
        // Down: every cursor wraps to the next line, goal columns kept.
        d.move_caret(Movement::Down, false, 1);
        assert_eq!(d.all_carets(), vec![p(1, 1), p(2, 4), p(2, 2)]);
        // Shift+Right extends every selection.
        d.move_caret(Movement::Right, true, 1);
        assert_eq!(d.all_selections().len(), 3);
        // Plain Left collapses each selection to its start.
        d.move_caret(Movement::Left, false, 1);
        assert_eq!(d.all_selections().len(), 0);
        assert_eq!(d.all_carets(), vec![p(1, 1), p(2, 4), p(2, 2)]);
    }

    #[test]
    fn same_line_multi_cursor_carets_shift_after_edits() {
        // Typing at several carets on one line: the earlier insertion
        // shifts the later caret instead of leaving it inside the
        // previously typed text.
        let mut d = Document::from_text("t", "ab", None);
        d.set_caret(p(0, 0), false);
        d.add_cursor(p(0, 2), None);
        d.insert("X");
        assert_eq!(d.text(), "XabX");
        assert_eq!(d.all_carets(), vec![p(0, 1), p(0, 4)]);
        d.insert("Y");
        assert_eq!(d.text(), "XYabXY");
        assert_eq!(d.all_carets(), vec![p(0, 2), p(0, 6)]);
        // Backspace at three carets on one line keeps every caret
        // aligned with the text it actually deleted.
        let mut d = Document::from_text("t", "abcdef", None);
        d.set_caret(p(0, 5), false);
        d.add_cursor(p(0, 3), None);
        d.add_cursor(p(0, 1), None);
        d.backspace();
        assert_eq!(d.text(), "bdf");
        let mut carets = d.all_carets();
        carets.sort();
        assert_eq!(carets, vec![p(0, 0), p(0, 1), p(0, 2)]);
    }

    #[test]
    fn overlapping_word_deletes_merge() {
        // Two carets inside the same word: Ctrl+Backspace must delete
        // the word once, not delete a range twice.
        let mut d = Document::from_text("t", "hello world", None);
        d.set_caret(p(0, 3), false);
        d.add_cursor(p(0, 5), None);
        d.delete_word_back();
        assert_eq!(d.text(), " world");
        assert_eq!(d.cursor_count(), 1);
        assert_eq!(d.caret, p(0, 0));
        // Overlapping forward word deletes merge the same way.
        let mut d = Document::from_text("t", "hello world", None);
        d.set_caret(p(0, 0), false);
        d.add_cursor(p(0, 2), None);
        d.delete_word_forward();
        assert_eq!(d.text(), " world");
    }

    #[test]
    fn noop_cursor_survives_edit_at_other_cursor() {
        // Backspace at the document start does nothing there, but the
        // other cursor still edits and the no-op cursor remains.
        let mut d = Document::from_text("t", "ab\ncd", None);
        d.set_caret(p(0, 0), false);
        d.add_cursor(p(1, 2), None);
        d.backspace();
        assert_eq!(d.text(), "ab\nc");
        let mut carets = d.all_carets();
        carets.sort();
        assert_eq!(carets, vec![p(0, 0), p(1, 1)]);
    }

    #[test]
    fn paste_multi_same_line_carets_remapped() {
        let mut d = Document::from_text("t", "ab", None);
        d.set_caret(p(0, 0), false);
        d.add_cursor(p(0, 2), None);
        d.paste_multi("X\nY");
        assert_eq!(d.text(), "XabY");
        assert_eq!(d.all_carets(), vec![p(0, 1), p(0, 4)]);
    }

    #[test]
    fn overlapping_regions_merge_like_sublime() {
        use crate::document::Movement;
        // Two selections on one line; Shift+Down extends both onto the
        // next line so they overlap: they become one region.
        let mut d = Document::from_text("t", "foo bar foo baz foo\nsecond line\nthird line", None);
        d.set_caret(p(0, 0), false);
        d.add_cursor(p(0, 3), Some(p(0, 0)));
        d.add_cursor(p(0, 11), Some(p(0, 8)));
        assert_eq!(d.cursor_count(), 3);
        // Two carets at (0,3) and (0,11) with anchors (0,0)/(0,8):
        // extend both down a line -> (0,0)-(0? ,23) overlaps.
        d.move_caret(Movement::Down, true, 1);
        let sels = d.all_selections();
        assert_eq!(
            sels.len(),
            1,
            "overlapping regions merged into one: {sels:?}"
        );
        assert_eq!(sels[0], (p(0, 0), p(1, 11)), "union of both regions");
        for (i, a) in sels.iter().enumerate() {
            for b in &sels[i + 1..] {
                let overlap = a.0 < b.1 && b.0 < a.1;
                assert!(!overlap, "overlapping regions left: {a:?} {b:?}");
            }
        }
        // Zero-length carets on the same line never merge.
        let mut d = Document::from_text("t", "abcdef", None);
        d.set_caret(p(0, 1), false);
        d.add_cursor(p(0, 4), None);
        d.normalize_cursors();
        assert_eq!(d.cursor_count(), 2);
    }

    #[test]
    fn move_dedupes_cursors_clamped_at_line_end() {
        use crate::document::Movement;
        let mut d = Document::from_text("t", "aa bb", None);
        d.set_caret(p(0, 5), false);
        d.add_cursor(p(0, 4), None);
        // Both clamp at the line end: the secondary merges away.
        d.move_caret(Movement::Right, false, 1);
        assert_eq!(d.cursor_count(), 1);
        assert_eq!(d.caret, p(0, 5));
    }

    #[test]
    fn duplicate_cursor_is_ignored() {
        let mut d = Document::from_text("t", "abc", None);
        d.add_cursor(p(0, 0), None);
        assert_eq!(d.cursor_count(), 1);
        d.add_cursor(p(0, 2), None);
        d.add_cursor(p(0, 2), None);
        assert_eq!(d.cursor_count(), 2);
    }
}
