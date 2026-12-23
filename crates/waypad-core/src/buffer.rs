//! Line-based text buffer over a piece table.
//!
//! Storage is a [`PieceTable`] (original bytes immutable, edits in a
//! small append buffer), so the document never holds a second full
//! copy of its text. A [`PieceLines`] index is rebuilt after edits to
//! serve line ranges. Columns are counted in **chars**, never bytes.
//!
//! `line()` returns `Cow<str>`: a piece table cannot hand out a
//! borrowed line without materializing it, so lines are copied on
//! demand (a future incremental index can make this cheaper).
//!
//! A text ending in a newline is represented by a trailing empty
//! line: `"a\nb\n"` has 3 lines.

use std::borrow::Cow;
use std::sync::Arc;

use crate::piece_table::{PieceLines, PieceTable};

/// A position in the buffer: 0-based line and 0-based char column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

impl Pos {
    pub fn new(line: usize, col: usize) -> Self {
        Self { line, col }
    }
}

/// Byte offset of a char index inside `s` (clamped to the end).
pub fn byte_of(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}

/// Char count of `s`.
pub fn char_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        s.chars().count()
    }
}

/// End position after inserting `text` at `start`.
fn advance(start: Pos, text: &str) -> Pos {
    match text.rsplit_once('\n') {
        None => Pos::new(start.line, start.col + char_len(text)),
        Some((head, tail)) => Pos::new(start.line + head.matches('\n').count() + 1, char_len(tail)),
    }
}

const NIL: u32 = u32::MAX;

/// One node of the order-statistic treap: a line's `char_count + 1`
/// plus subtree aggregates (lines below, chars below), so line lookups
/// and offsets stay O(log n) while lines are inserted or removed.
#[derive(Clone, Copy, Debug)]
struct CountNode {
    sum: u64,
    value: u32,
    size: u32,
    left: u32,
    right: u32,
}

/// Treap priority of a node slot: a fixed pseudorandom value, so it
/// costs no memory and stays stable across merges (slots keep their
/// identity until freed).
fn prio(i: u32) -> u32 {
    let mut x = (i as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (x ^ (x >> 31)) as u32
}

/// Per-line char counts (`+1` each) in an implicit treap keyed by line
/// order. Unlike a Fenwick tree it can insert and remove lines at an
/// index without shifting every entry: edits that add or remove lines
/// cost O(log n), not O(lines).
#[derive(Clone, Debug)]
struct LineCounts {
    nodes: Vec<CountNode>,
    free: Vec<u32>,
    root: u32,
}

impl LineCounts {
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            free: Vec::new(),
            root: NIL,
        }
    }

    fn from_values(values: impl Iterator<Item = u32>) -> Self {
        let mut s = Self::new();
        s.root = s.build(values);
        s
    }

    fn alloc(&mut self, value: u32) -> u32 {
        let node = CountNode {
            sum: value as u64,
            value,
            size: 1,
            left: NIL,
            right: NIL,
        };
        match self.free.pop() {
            Some(i) => {
                self.nodes[i as usize] = node;
                i
            }
            None => {
                self.nodes.push(node);
                (self.nodes.len() - 1) as u32
            }
        }
    }

    fn release(&mut self, t: u32) {
        let mut stack = vec![t];
        while let Some(n) = stack.pop() {
            if n == NIL {
                continue;
            }
            let node = self.nodes[n as usize];
            stack.push(node.left);
            stack.push(node.right);
            self.free.push(n);
        }
    }

    fn size(&self, t: u32) -> u32 {
        if t == NIL {
            0
        } else {
            self.nodes[t as usize].size
        }
    }

    fn sum(&self, t: u32) -> u64 {
        if t == NIL {
            0
        } else {
            self.nodes[t as usize].sum
        }
    }

    fn pull(&mut self, t: u32) {
        let (l, r) = (self.nodes[t as usize].left, self.nodes[t as usize].right);
        let (ls, rs) = (self.size(l), self.size(r));
        let (lsum, rsum) = (self.sum(l), self.sum(r));
        let n = &mut self.nodes[t as usize];
        n.size = 1 + ls + rs;
        n.sum = n.value as u64 + lsum + rsum;
    }

    fn merge(&mut self, a: u32, b: u32) -> u32 {
        if a == NIL {
            return b;
        }
        if b == NIL {
            return a;
        }
        if prio(a) > prio(b) {
            let r = self.nodes[a as usize].right;
            let m = self.merge(r, b);
            self.nodes[a as usize].right = m;
            self.pull(a);
            a
        } else {
            let l = self.nodes[b as usize].left;
            let m = self.merge(a, l);
            self.nodes[b as usize].left = m;
            self.pull(b);
            b
        }
    }

    /// Split into (first `k` lines, the rest).
    fn split(&mut self, t: u32, k: usize) -> (u32, u32) {
        if t == NIL {
            return (NIL, NIL);
        }
        let left = self.nodes[t as usize].left;
        let ls = self.size(left) as usize;
        if k <= ls {
            let (a, b) = self.split(left, k);
            self.nodes[t as usize].left = b;
            self.pull(t);
            (a, t)
        } else {
            let right = self.nodes[t as usize].right;
            let (a, b) = self.split(right, k - ls - 1);
            self.nodes[t as usize].right = a;
            self.pull(t);
            (t, b)
        }
    }

    /// Build a treap from values in order (Cartesian tree by priority).
    fn build(&mut self, values: impl Iterator<Item = u32>) -> u32 {
        let mut stack: Vec<u32> = Vec::new();
        for v in values {
            let idx = self.alloc(v);
            let mut last = NIL;
            while let Some(&top) = stack.last() {
                if prio(top) < prio(idx) {
                    last = stack.pop().unwrap();
                } else {
                    break;
                }
            }
            self.nodes[idx as usize].left = last;
            if let Some(&top) = stack.last() {
                self.nodes[top as usize].right = idx;
            }
            stack.push(idx);
        }
        let root = stack.first().copied().unwrap_or(NIL);
        // Pull aggregates bottom-up (post-order).
        let mut order = Vec::new();
        let mut todo = vec![root];
        while let Some(n) = todo.pop() {
            if n == NIL {
                continue;
            }
            order.push(n);
            todo.push(self.nodes[n as usize].left);
            todo.push(self.nodes[n as usize].right);
        }
        for n in order.into_iter().rev() {
            self.pull(n);
        }
        root
    }

    fn len(&self) -> usize {
        self.size(self.root) as usize
    }

    fn total(&self) -> u64 {
        self.sum(self.root)
    }

    fn get(&self, i: usize) -> u32 {
        let mut t = self.root;
        let mut i = i;
        while t != NIL {
            let n = &self.nodes[t as usize];
            let ls = self.size(n.left) as usize;
            if i < ls {
                t = n.left;
            } else if i == ls {
                return n.value;
            } else {
                i -= ls + 1;
                t = n.right;
            }
        }
        0
    }

    fn set(&mut self, i: usize, value: u32) {
        if self.root != NIL {
            self.set_rec(self.root, i, value);
        }
    }

    fn set_rec(&mut self, t: u32, i: usize, value: u32) {
        let ls = self.size(self.nodes[t as usize].left) as usize;
        if i < ls {
            let l = self.nodes[t as usize].left;
            self.set_rec(l, i, value);
        } else if i == ls {
            self.nodes[t as usize].value = value;
        } else {
            let r = self.nodes[t as usize].right;
            self.set_rec(r, i - ls - 1, value);
        }
        self.pull(t);
    }

    fn insert_at(&mut self, i: usize, values: impl Iterator<Item = u32>) {
        let batch = self.build(values);
        let (a, b) = self.split(self.root, i);
        let ab = self.merge(a, batch);
        self.root = self.merge(ab, b);
    }

    fn remove_range(&mut self, range: std::ops::Range<usize>) {
        if range.is_empty() {
            return;
        }
        let (a, rest) = self.split(self.root, range.start);
        let (mid, b) = self.split(rest, range.len());
        self.root = self.merge(a, b);
        self.release(mid);
    }

    /// Sum of values in `[0, i)`.
    fn prefix(&self, i: usize) -> u64 {
        let mut t = self.root;
        let mut i = i;
        let mut acc = 0;
        while t != NIL && i > 0 {
            let n = &self.nodes[t as usize];
            let ls = self.size(n.left) as usize;
            if i <= ls {
                t = n.left;
            } else {
                acc += self.sum(n.left) + n.value as u64;
                i -= ls + 1;
                t = n.right;
            }
        }
        acc
    }

    /// `(index, remainder)` such that `prefix(index) <= target <
    /// prefix(index + 1)`.
    fn find(&self, target: u64) -> (usize, u64) {
        let mut t = self.root;
        let mut target = target;
        let mut idx = 0usize;
        while t != NIL {
            let n = &self.nodes[t as usize];
            let lsum = self.sum(n.left);
            let ls = self.size(n.left) as usize;
            if target < lsum {
                t = n.left;
            } else {
                target -= lsum;
                if target < n.value as u64 {
                    return (idx + ls, target);
                }
                target -= n.value as u64;
                idx += ls + 1;
                t = n.right;
            }
        }
        (idx, target)
    }
}

pub struct TextBuffer {
    table: PieceTable,
    lines: PieceLines,
    /// Char count per line (`+1`) in an order-statistic treap,
    /// maintained incrementally so line_len/offset/pos_at never
    /// materialize text and line insert/remove stay O(log n).
    counts: LineCounts,
}

impl Default for TextBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl TextBuffer {
    pub fn new() -> Self {
        Self::from_text("")
    }

    pub fn from_text(text: &str) -> Self {
        let table = PieceTable::new(Arc::new(text.as_bytes().to_vec()));
        let lines = table.lines();
        // One sequential pass over the source; per-line index
        // lookups would rescan within blocks.
        let counts =
            LineCounts::from_values(text.split('\n').map(|l| l.chars().count() as u32 + 1));
        debug_assert_eq!(counts.len(), lines.line_count());
        Self {
            table,
            lines,
            counts,
        }
    }

    /// Char count of a line range excluding its trailing newline.
    fn chars_of(&self, line: usize) -> usize {
        self.counts.get(line).saturating_sub(1) as usize
    }

    fn prefix_suffix(&self, line: usize, local: usize) -> (usize, usize) {
        let (ls, le) = self.lines.byte_range(&self.table, line);
        let bytes = self.table.range_bytes(ls, le.min(ls + local.max(0)));
        let prefix = char_len(&String::from_utf8_lossy(&bytes));
        (prefix, self.chars_of(line).saturating_sub(prefix))
    }

    pub fn to_text(&self) -> String {
        self.table.text()
    }

    /// Stream the text to a writer without materializing it.
    pub fn write_to(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        self.table.write_to(w)
    }

    /// Stream the text with `\n` replaced by `nl`.
    pub fn write_with_newline(
        &self,
        w: &mut impl std::io::Write,
        nl: &[u8],
    ) -> std::io::Result<()> {
        self.table.write_with_newline(w, nl)
    }

    pub fn line_count(&self) -> usize {
        // The treap and the byte line index are updated together; the
        // treap is the authority for the count used by positions.
        self.counts.len()
    }

    pub fn line(&self, line: usize) -> Cow<'_, str> {
        if line >= self.line_count() {
            return Cow::Borrowed("");
        }
        Cow::Owned(self.lines.line_str(&self.table, line))
    }

    /// Length of a line in chars.
    pub fn line_len(&self, line: usize) -> usize {
        self.chars_of(line)
    }

    /// Total number of chars, newlines included.
    pub fn char_count(&self) -> usize {
        (self.counts.total() as usize).saturating_sub(1)
    }

    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// Clamp a position to the buffer (line and column).
    pub fn clamp(&self, p: Pos) -> Pos {
        let line = p.line.min(self.line_count() - 1);
        Pos::new(line, p.col.min(self.line_len(line)))
    }

    pub fn line_start(&self, line: usize) -> Pos {
        Pos::new(line.min(self.line_count() - 1), 0)
    }

    pub fn line_end(&self, line: usize) -> Pos {
        let line = line.min(self.line_count() - 1);
        Pos::new(line, self.line_len(line))
    }

    pub fn doc_end(&self) -> Pos {
        self.line_end(self.line_count() - 1)
    }

    /// Next char position (across line ends).
    pub fn next_pos(&self, p: Pos) -> Pos {
        let p = self.clamp(p);
        if p.col < self.line_len(p.line) {
            Pos::new(p.line, p.col + 1)
        } else if p.line + 1 < self.line_count() {
            Pos::new(p.line + 1, 0)
        } else {
            p
        }
    }

    /// Previous char position (across line ends).
    pub fn prev_pos(&self, p: Pos) -> Pos {
        let p = self.clamp(p);
        if p.col > 0 {
            Pos::new(p.line, p.col - 1)
        } else if p.line > 0 {
            self.line_end(p.line - 1)
        } else {
            p
        }
    }

    pub fn char_at(&self, p: Pos) -> Option<char> {
        let p = self.clamp(p);
        self.line(p.line).chars().nth(p.col)
    }

    /// Byte offset of a position in the whole document.
    fn pos_byte(&self, p: Pos) -> usize {
        let p = self.clamp(p);
        let (start, _) = self.lines.byte_range(&self.table, p.line);
        start + byte_of(&self.line(p.line), p.col)
    }

    /// Insert `text` (may contain newlines) at `p`; returns the
    /// position just after the inserted text.
    pub fn insert(&mut self, p: Pos, text: &str) -> Pos {
        let p = self.clamp(p);
        if text.is_empty() {
            return p;
        }
        let at = self.pos_byte(p);
        // Char-count bookkeeping for the affected line(s).
        let line = self.lines.line_at_byte(&self.table, at);
        let (ls, _) = self.lines.byte_range(&self.table, line);
        let (prefix, suffix) = self.prefix_suffix(line, at - ls);
        let (first, rest) = match text.split_once('\n') {
            Some((f, r)) => (f, Some(r)),
            None => (text, None),
        };
        if let Some(rest) = rest {
            self.counts.set(line, (prefix + char_len(first) + 1) as u32);
            // Insert one node per new line; the trailing suffix
            // belongs to the last inserted line.
            let added = rest.split('\n').count();
            let mut parts = rest.split('\n');
            let values = (0..added).map(|k| {
                let n = char_len(parts.next().unwrap_or("")) as u32 + 1;
                if k + 1 == added {
                    n + suffix as u32
                } else {
                    n
                }
            });
            self.counts.insert_at(line + 1, values);
        } else {
            // No newline: one update, the suffix stays on the line.
            self.counts
                .set(line, (prefix + char_len(first) + suffix + 1) as u32);
        }
        self.table.insert(at, text);
        self.lines.apply_insert(&self.table, at, text);
        self.clamp(advance(p, text))
    }

    /// Text between `a` and `b` (order-insensitive, clamped).
    pub fn slice(&self, a: Pos, b: Pos) -> String {
        let (a, b) = {
            let a = self.clamp(a);
            let b = self.clamp(b);
            if a <= b {
                (a, b)
            } else {
                (b, a)
            }
        };
        if a == b {
            return String::new();
        }
        let bytes = self.table.range_bytes(self.pos_byte(a), self.pos_byte(b));
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Delete between `a` and `b` (order-insensitive); returns the
    /// removed text.
    pub fn delete(&mut self, a: Pos, b: Pos) -> String {
        let a = self.clamp(a);
        let b = self.clamp(b);
        let (a, b) = if a <= b { (a, b) } else { (b, a) };
        if a == b {
            return String::new();
        }
        let removed = self.slice(a, b);
        let (sa, sb) = (self.pos_byte(a), self.pos_byte(b));
        let p = self.lines.line_at_byte(&self.table, sa);
        let q = self.lines.line_at_byte(&self.table, sb);
        let (pls, _) = self.lines.byte_range(&self.table, p);
        let (qls, _) = self.lines.byte_range(&self.table, q);
        let (prefix, _) = self.prefix_suffix(p, sa - pls);
        let (_, suffix) = self.prefix_suffix(q, sb - qls);
        self.counts.set(p, (prefix + suffix + 1) as u32);
        if p != q {
            self.counts.remove_range(p + 1..q + 1);
        }
        self.table.delete(sa, sb - sa);
        self.lines.apply_delete(&self.table, sa, sb - sa, q - p);
        removed
    }

    /// Char offset of `p` from the start of the buffer.
    pub fn offset(&self, p: Pos) -> usize {
        let p = self.clamp(p);
        self.counts.prefix(p.line) as usize + p.col
    }

    /// Inverse of [`TextBuffer::offset`].
    pub fn pos_at(&self, offset: usize) -> Pos {
        if offset >= self.char_count() {
            return self.doc_end();
        }
        let (line, rem) = self.counts.find(offset as u64);
        Pos::new(line.min(self.line_count() - 1), rem as usize)
    }

    /// Is the char at `p` part of a word (alnum or underscore)?
    pub fn is_word_char_at(&self, p: Pos) -> bool {
        self.char_at(p).map(is_word_char).unwrap_or(false)
    }

    /// Start of the word (or punctuation/space run) before `p`.
    pub fn word_left(&self, p: Pos) -> Pos {
        let mut cur = self.clamp(p);
        while cur.col > 0 || cur.line > 0 {
            match self.char_at(self.prev_pos(cur)) {
                Some(c) if c.is_whitespace() => cur = self.prev_pos(cur),
                _ => break,
            }
        }
        let wordy = self.is_word_char_at(self.prev_pos(cur));
        while cur.col > 0 || cur.line > 0 {
            let prev = self.prev_pos(cur);
            match self.char_at(prev) {
                Some(c) if !c.is_whitespace() && is_word_char(c) == wordy => cur = prev,
                _ => break,
            }
        }
        cur
    }

    /// End of the word (or punctuation/space run) after `p`.
    pub fn word_right(&self, p: Pos) -> Pos {
        let mut cur = self.clamp(p);
        while cur < self.doc_end() {
            match self.char_at(cur) {
                Some(c) if c.is_whitespace() => cur = self.next_pos(cur),
                _ => break,
            }
        }
        let wordy = self.is_word_char_at(cur);
        while cur < self.doc_end() {
            match self.char_at(cur) {
                Some(c) if !c.is_whitespace() && is_word_char(c) == wordy => {
                    cur = self.next_pos(cur)
                }
                _ => break,
            }
        }
        cur
    }

    /// Span of the word around `p` (double-click selection).
    pub fn word_span(&self, p: Pos) -> (Pos, Pos) {
        let p = self.clamp(p);
        if self.char_at(p).map(is_word_char).unwrap_or(false) {
            let mut lo = p;
            while lo.col > 0 || lo.line > 0 {
                let prev = self.prev_pos(lo);
                if self.char_at(prev).map(is_word_char).unwrap_or(false) {
                    lo = prev;
                } else {
                    break;
                }
            }
            let mut hi = self.next_pos(p);
            while self.char_at(hi).map(is_word_char).unwrap_or(false) {
                hi = self.next_pos(hi);
            }
            (lo, hi)
        } else {
            (self.word_left(p), self.word_right(p))
        }
    }
}

pub fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(line: usize, col: usize) -> Pos {
        Pos::new(line, col)
    }

    #[test]
    fn roundtrip_text() {
        for s in ["", "a", "a\n", "\n", "a\nb\nc", "héllo\nwörld\n"] {
            assert_eq!(TextBuffer::from_text(s).to_text(), s);
        }
    }

    #[test]
    fn insert_single_line() {
        let mut b = TextBuffer::from_text("hello world");
        let end = b.insert(p(0, 5), " brave");
        assert_eq!(end, p(0, 11));
        assert_eq!(b.to_text(), "hello brave world");
    }

    #[test]
    fn insert_multiline() {
        let mut b = TextBuffer::from_text("ac\ndf");
        let end = b.insert(p(0, 1), "X\nY\nZ");
        assert_eq!(b.to_text(), "aX\nY\nZc\ndf");
        assert_eq!(end, p(2, 1));
    }

    #[test]
    fn insert_at_line_end() {
        let mut b = TextBuffer::from_text("ab\ncd");
        b.insert(p(0, 2), "\n");
        assert_eq!(b.to_text(), "ab\n\ncd");
    }

    #[test]
    fn delete_same_line() {
        let mut b = TextBuffer::from_text("hello world");
        let removed = b.delete(p(0, 5), p(0, 11));
        assert_eq!(removed, " world");
        assert_eq!(b.to_text(), "hello");
    }

    #[test]
    fn delete_across_lines() {
        let mut b = TextBuffer::from_text("abc\ndef\nghi");
        let removed = b.delete(p(0, 1), p(2, 1));
        assert_eq!(removed, "bc\ndef\ng");
        assert_eq!(b.to_text(), "ahi");
    }

    #[test]
    fn delete_to_empty_line() {
        let mut b = TextBuffer::from_text("ab\ncd");
        b.delete(p(0, 2), p(1, 0));
        assert_eq!(b.to_text(), "abcd");
    }

    #[test]
    fn delete_reversed_range() {
        let mut b = TextBuffer::from_text("abcdef");
        let removed = b.delete(p(0, 4), p(0, 1));
        assert_eq!(removed, "bcd");
        assert_eq!(b.to_text(), "aef");
    }

    #[test]
    fn unicode_columns() {
        let mut b = TextBuffer::from_text("héllo\nwörld");
        assert_eq!(b.slice(p(0, 1), p(0, 3)), "él");
        b.delete(p(0, 1), p(0, 2));
        assert_eq!(b.to_text(), "hllo\nwörld");
        b.insert(p(1, 1), "X");
        assert_eq!(b.to_text(), "hllo\nwXörld");
    }

    #[test]
    fn offsets_roundtrip() {
        let b = TextBuffer::from_text("ab\ncde\n\nf");
        let total = b.char_count();
        for off in 0..=total {
            let pos = b.pos_at(off);
            assert_eq!(b.offset(pos), off, "offset {off} -> {pos:?}");
        }
    }

    #[test]
    fn word_moves() {
        let b = TextBuffer::from_text("foo baz_qux  bar");
        assert_eq!(b.word_right(p(0, 0)), p(0, 3));
        assert_eq!(b.word_right(p(0, 3)), p(0, 11));
        assert_eq!(b.word_left(p(0, 13)), p(0, 4));
        assert_eq!(b.word_left(p(0, 11)), p(0, 4));
        assert_eq!(b.word_span(p(0, 5)), (p(0, 4), p(0, 11)));
    }

    #[test]
    fn next_prev_cross_lines() {
        let b = TextBuffer::from_text("ab\nc");
        assert_eq!(b.next_pos(p(0, 2)), p(1, 0));
        assert_eq!(b.prev_pos(p(1, 0)), p(0, 2));
        assert_eq!(b.next_pos(p(1, 1)), p(1, 1));
    }

    #[test]
    fn line_access() {
        let b = TextBuffer::from_text("one\ntwö\nthree");
        assert_eq!(&*b.line(1), "twö");
        assert_eq!(b.line_len(1), 3);
        assert_eq!(b.line_count(), 3);
        assert_eq!(&*b.line(99), "");
        assert_eq!(b.char_count(), 13);
    }

    #[test]
    fn many_edits_stay_consistent() {
        let mut b = TextBuffer::from_text("start");
        let mut model = "start".to_string();
        let mut seed: u64 = 7;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % n.max(1)
        };
        for _ in 0..100 {
            if model.is_empty() || rnd(3) != 0 {
                let off = rnd(b.char_count() + 1);
                let at = b.pos_at(off);
                let txt = ["x", "\n", "ab\ncd", " é"][rnd(4)];
                b.insert(at, txt);
                let bp = byte_pos(&model, at);
                model.insert_str(bp, txt);
            } else {
                let off = rnd(b.char_count());
                let n = rnd(b.char_count() - off) + 1;
                let a = b.pos_at(off);
                let bb = b.pos_at(off + n);
                b.delete(a, bb);
                let s = byte_pos(&model, a);
                let e = byte_pos(&model, bb);
                model.replace_range(s..e, "");
            }
            assert_eq!(b.to_text(), model);
        }
    }

    #[test]
    fn char_counts_match_materialized_lines() {
        let mut b = TextBuffer::from_text("héllo\nwörld\n");
        let mut seed: u64 = 424242;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % n.max(1)
        };
        for _ in 0..120 {
            if rnd(3) != 0 {
                let at = b.pos_at(rnd(b.char_count() + 1));
                b.insert(at, ["é", "x\ny", "\n", "ok"][rnd(4)]);
            } else if b.char_count() > 0 {
                let off = rnd(b.char_count());
                let n = rnd(b.char_count() - off) + 1;
                let (a, e) = (b.pos_at(off), b.pos_at(off + n));
                b.delete(a, e);
            }
            let text = b.table.text();
            let expected: Vec<&str> = text.split('\n').collect();
            assert_eq!(b.line_count(), expected.len());
            for (i, line) in expected.iter().enumerate() {
                assert_eq!(b.line_len(i), line.chars().count(), "line {i} of {text:?}");
            }
            assert_eq!(b.char_count(), text.chars().count());
        }
    }

    #[test]
    fn line_counts_match_linear_scan() {
        let mut b = TextBuffer::from_text("abc\ndefgh\nij");
        let mut seed: u64 = 777;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % n.max(1)
        };
        for _ in 0..80 {
            if rnd(3) != 0 {
                let at = b.pos_at(rnd(b.char_count() + 1));
                b.insert(at, ["x", "\nline", "é\n", "zz"][rnd(4)]);
            } else if b.char_count() > 0 {
                let off = rnd(b.char_count());
                let n = rnd(b.char_count() - off) + 1;
                let (a, e) = (b.pos_at(off), b.pos_at(off + n));
                b.delete(a, e);
            }
            // Prefix sums equal a linear scan over the line counts.
            let mut acc = 0u64;
            assert_eq!(b.counts.prefix(0), 0);
            for i in 0..b.line_count() {
                acc += (b.line_len(i) + 1) as u64;
                assert_eq!(b.counts.prefix(i + 1), acc, "line {i}");
            }
            // offset and pos_at stay inverses.
            for off in 0..=b.char_count() {
                assert_eq!(b.offset(b.pos_at(off)), off, "offset {off}");
            }
        }
    }

    #[test]
    fn line_counts_treap_matches_vec_model() {
        let mut t = LineCounts::new();
        let mut model: Vec<u32> = Vec::new();
        let mut seed: u64 = 99;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % n.max(1)
        };
        for step in 0..300 {
            match rnd(3) {
                0 => {
                    let at = rnd(model.len() + 1);
                    let k = 1 + rnd(4);
                    let vals: Vec<u32> = (0..k).map(|_| (rnd(5) + 1) as u32).collect();
                    t.insert_at(at, vals.iter().copied());
                    for (j, v) in vals.iter().enumerate() {
                        model.insert(at + j, *v);
                    }
                }
                1 if !model.is_empty() => {
                    let at = rnd(model.len());
                    let n = 1 + rnd((model.len() - at).min(4));
                    t.remove_range(at..at + n);
                    model.drain(at..at + n);
                }
                2 if !model.is_empty() => {
                    let at = rnd(model.len());
                    let v = (rnd(5) + 1) as u32;
                    t.set(at, v);
                    model[at] = v;
                }
                _ => {}
            }
            assert_eq!(t.len(), model.len(), "step {step}");
            assert_eq!(
                t.total(),
                model.iter().map(|v| *v as u64).sum::<u64>(),
                "step {step}"
            );
            let mut acc = 0;
            assert_eq!(t.prefix(0), 0);
            for (i, v) in model.iter().enumerate() {
                assert_eq!(t.get(i), *v, "step {step} get {i}");
                acc += *v as u64;
                assert_eq!(t.prefix(i + 1), acc, "step {step} prefix {i}");
            }
            // Every position inside the total maps back to its line.
            let mut base = 0u64;
            for (i, v) in model.iter().enumerate() {
                for r in 0..*v as u64 {
                    assert_eq!(t.find(base + r), (i, r), "step {step} find {}", base + r);
                }
                base += *v as u64;
            }
            assert_eq!(t.find(base), (model.len(), 0));
        }
    }

    /// Byte offset of a char-based position in a model string.
    fn byte_pos(s: &str, pos: Pos) -> usize {
        let mut chars = 0;
        for (line, text) in s.split('\n').enumerate() {
            if line == pos.line {
                let col = pos.col.min(text.chars().count());
                return chars
                    + text
                        .char_indices()
                        .nth(col)
                        .map(|(b, _)| b)
                        .unwrap_or(text.len());
            }
            chars += text.len() + 1; // byte offset, not chars
        }
        s.len()
    }
}
