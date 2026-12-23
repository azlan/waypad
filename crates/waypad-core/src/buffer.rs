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
    s.chars().count()
}

/// End position after inserting `text` at `start`.
fn advance(start: Pos, text: &str) -> Pos {
    let parts: Vec<&str> = text.split('\n').collect();
    if parts.len() == 1 {
        Pos::new(start.line, start.col + char_len(parts[0]))
    } else {
        Pos::new(
            start.line + parts.len() - 1,
            char_len(parts[parts.len() - 1]),
        )
    }
}

/// Fenwick tree (binary indexed tree) over `char_count + 1` per line:
/// prefix sums and offset -> line lookup in O(log n). Line insertions
/// shift indices, which a Fenwick tree cannot do, so it is rebuilt
/// only when the line count changes (single-line edits stay O(log n)).
#[derive(Clone, Debug, Default)]
struct Fenwick {
    tree: Vec<u64>,
}

impl Fenwick {
    fn build(values: &[usize]) -> Self {
        let n = values.len();
        let mut tree = vec![0u64; n + 1];
        for (i, v) in values.iter().enumerate() {
            tree[i + 1] += *v as u64;
            let k = i + 1;
            let parent = k + (k & k.wrapping_neg()); // k + lowbit(k)
            if parent <= n {
                tree[parent] += tree[i + 1];
            }
        }
        Self { tree }
    }

    /// Rebuild in place from `(char_count + 1)` values, reusing the
    /// allocation (the rebuild runs on every line-count change).
    fn rebuild_from(&mut self, values: impl ExactSizeIterator<Item = u64>) {
        self.tree.clear();
        self.tree.push(0);
        self.tree.extend(values);
        let n = self.tree.len() - 1;
        for k in 1..=n {
            let parent = k + (k & k.wrapping_neg());
            if parent <= n {
                let v = self.tree[k];
                self.tree[parent] += v;
            }
        }
    }

    fn add(&mut self, index: usize, delta: i64) {
        let mut i = index + 1;
        while i < self.tree.len() {
            self.tree[i] = (self.tree[i] as i64 + delta).max(0) as u64;
            i += i & i.wrapping_neg();
        }
    }

    /// Sum of values in `[0, index)`.
    fn prefix(&self, index: usize) -> u64 {
        let mut i = index.min(self.tree.len().saturating_sub(1));
        let mut sum = 0u64;
        while i > 0 {
            sum += self.tree[i];
            i &= i - 1;
        }
        sum
    }

    /// `(index, remainder)` such that `prefix(index) <= target <
    /// prefix(index + 1)`.
    fn find(&self, target: u64) -> (usize, u64) {
        let mut idx = 0usize;
        let mut rem = target;
        let mut bit = self.tree.len().next_power_of_two() >> 1;
        while bit > 0 {
            let next = idx + bit;
            if next < self.tree.len() && self.tree[next] <= rem {
                idx = next;
                rem -= self.tree[next];
            }
            bit >>= 1;
        }
        (idx, rem)
    }
}

pub struct TextBuffer {
    table: PieceTable,
    lines: PieceLines,
    /// Char count per line (parallel to `lines`), maintained
    /// incrementally so line_len/offset/pos_at never materialize text.
    char_counts: Vec<usize>,
    /// Prefix sums of `char_counts[i] + 1` for O(log n) offsets.
    fen: Fenwick,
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
        let char_counts: Vec<usize> = (0..lines.line_count())
            .map(|i| {
                String::from_utf8_lossy(&lines.line(&table, i))
                    .chars()
                    .count()
            })
            .collect();
        let fen = Fenwick::build(&char_counts.iter().map(|c| c + 1).collect::<Vec<_>>());
        Self {
            table,
            lines,
            char_counts,
            fen,
        }
    }

    /// Rebuild the prefix structure after the line count changed.
    fn rebuild_fen(&mut self) {
        self.fen
            .rebuild_from(self.char_counts.iter().map(|c| (c + 1) as u64));
    }

    /// Value currently stored for a line in the Fenwick tree.
    fn fen_line_value(&self, line: usize) -> i64 {
        (self.fen.prefix(line + 1) - self.fen.prefix(line)) as i64
    }

    /// Char count of a line range excluding its trailing newline.
    fn chars_of(&self, line: usize) -> usize {
        self.char_counts.get(line).copied().unwrap_or(0)
    }

    fn prefix_suffix(&self, line: usize, local: usize) -> (usize, usize) {
        let (ls, le) = self.lines.byte_range(line);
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
        self.lines.line_count()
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
        let n: usize = self.char_counts.iter().map(|c| c + 1).sum();
        n.saturating_sub(1)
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
        let (start, _) = self.lines.byte_range(p.line);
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
        let line = self.lines.line_at_byte(at);
        let (ls, _) = self.lines.byte_range(line);
        let (prefix, suffix) = self.prefix_suffix(line, at - ls);
        let (first, rest) = match text.split_once('\n') {
            Some((f, r)) => (f, Some(r)),
            None => (text, None),
        };
        let old_count = self.char_counts[line];
        self.char_counts[line] = prefix + char_len(first);
        if let Some(rest) = rest {
            // Splice the new lines in without collecting them first;
            // the trailing suffix belongs to the last inserted line.
            let added = rest.split('\n').count();
            self.char_counts
                .splice(line + 1..line + 1, rest.split('\n').map(char_len));
            self.char_counts[line + added] += suffix;
            self.rebuild_fen();
        } else {
            // No newline: the line's suffix stays on the same line.
            self.char_counts[line] += suffix;
            self.fen
                .add(line, (self.char_counts[line] - old_count) as i64);
        }
        self.table.insert(at, text);
        self.lines.apply_insert(at, text);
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
        let p = self.lines.line_at_byte(sa);
        let q = self.lines.line_at_byte(sb);
        let (pls, _) = self.lines.byte_range(p);
        let (qls, _) = self.lines.byte_range(q);
        let (prefix, _) = self.prefix_suffix(p, sa - pls);
        let (_, suffix) = self.prefix_suffix(q, sb - qls);
        self.char_counts[p] = prefix + suffix;
        if p == q {
            // The tree stores count + 1; the delta is the count change.
            let old = self.fen_line_value(p) - 1;
            self.fen.add(p, (prefix + suffix) as i64 - old);
        } else {
            self.char_counts.drain(p + 1..=q);
            self.rebuild_fen();
        }
        self.table.delete(sa, sb - sa);
        self.lines.apply_delete(sa, sb - sa);
        removed
    }

    /// Char offset of `p` from the start of the buffer.
    pub fn offset(&self, p: Pos) -> usize {
        let p = self.clamp(p);
        self.fen.prefix(p.line) as usize + p.col
    }

    /// Inverse of [`TextBuffer::offset`].
    pub fn pos_at(&self, offset: usize) -> Pos {
        if offset >= self.char_count() {
            return self.doc_end();
        }
        let (line, rem) = self.fen.find(offset as u64);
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
    fn fenwick_matches_linear_scan() {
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
            assert_eq!(b.fen.prefix(0), 0);
            for i in 0..b.line_count() {
                acc += (b.line_len(i) + 1) as u64;
                assert_eq!(b.fen.prefix(i + 1), acc, "line {i}");
            }
            // offset and pos_at stay inverses.
            for off in 0..=b.char_count() {
                assert_eq!(b.offset(b.pos_at(off)), off, "offset {off}");
            }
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
