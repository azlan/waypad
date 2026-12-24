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

use crate::piece_table::{ByteSource, PieceLines, PieceTable};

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

/// Lines per count block: blocks hold 1..=2x this many values.
const COUNT_BLOCK_LINES: usize = 1024;

/// Fenwick tree over `values` (1-based array, index 0 unused).
fn fenwick_build(values: impl Iterator<Item = u64>) -> Vec<u64> {
    let mut bit = vec![0u64];
    bit.extend(values);
    for i in 1..bit.len() {
        let j = i + (i & i.wrapping_neg());
        if j < bit.len() {
            let v = bit[i];
            bit[j] += v;
        }
    }
    bit
}

/// Largest index `idx` with `prefix(idx) <= target`.
fn fenwick_find(bit: &[u64], target: u64) -> usize {
    let mut idx = 0usize;
    let mut acc = 0u64;
    let mut mask = 1usize;
    while mask <= bit.len().saturating_sub(1) {
        mask <<= 1;
    }
    while mask > 0 {
        let next = idx + mask;
        if next < bit.len() && acc + bit[next] <= target {
            acc += bit[next];
            idx = next;
        }
        mask >>= 1;
    }
    idx
}

/// Per-line char counts (`+1` each) in variable-size blocks (split
/// at 2x `COUNT_BLOCK_LINES`) with Fenwick trees over block char
/// sums and block line counts. Storage is 8 bytes per line, which
/// matters for multi-million-line files; edits touch one block plus
/// O(log blocks) updates (a split or a spanning removal rebuilds).
#[derive(Clone, Debug)]
struct LineCounts {
    blocks: Vec<Vec<u64>>,
    /// Fenwick over block char sums.
    bit: Vec<u64>,
    /// Fenwick over block lengths (line offset of each block).
    sbit: Vec<u64>,
    len: usize,
    total: u64,
}

impl LineCounts {
    fn new() -> Self {
        Self {
            blocks: Vec::new(),
            bit: vec![0],
            sbit: vec![0],
            len: 0,
            total: 0,
        }
    }

    fn from_values(values: impl Iterator<Item = u64>) -> Self {
        let mut s = Self::new();
        for v in values {
            s.len += 1;
            s.total += v as u64;
            match s.blocks.last_mut() {
                Some(b) if b.len() < COUNT_BLOCK_LINES => b.push(v),
                _ => s.blocks.push(vec![v]),
            }
        }
        s.rebuild();
        s
    }

    fn rebuild(&mut self) {
        self.bit = fenwick_build(
            self.blocks
                .iter()
                .map(|b| b.iter().map(|v| *v as u64).sum()),
        );
        self.sbit = fenwick_build(self.blocks.iter().map(|b| b.len() as u64));
    }

    fn tree_add(bit: &mut [u64], b: usize, delta: i64) {
        let mut i = b + 1;
        while i < bit.len() {
            bit[i] = (bit[i] as i64 + delta) as u64;
            i += i & i.wrapping_neg();
        }
    }

    fn tree_prefix(bit: &[u64], b: usize) -> u64 {
        let mut i = b;
        let mut acc = 0u64;
        while i > 0 {
            acc += bit[i];
            i -= i & i.wrapping_neg();
        }
        acc
    }

    /// First line of block `b`.
    fn block_line(&self, b: usize) -> usize {
        Self::tree_prefix(&self.sbit, b) as usize
    }

    /// Block holding line `i` (the last one when `i == len`).
    fn block_of_line(&self, i: usize) -> usize {
        if self.blocks.is_empty() {
            return 0;
        }
        fenwick_find(&self.sbit, i as u64).min(self.blocks.len() - 1)
    }

    fn len(&self) -> usize {
        self.len
    }

    fn total(&self) -> u64 {
        self.total
    }

    fn get(&self, i: usize) -> u64 {
        if i >= self.len {
            return 0;
        }
        let b = self.block_of_line(i);
        let off = i - self.block_line(b);
        self.blocks[b][off]
    }

    fn set(&mut self, i: usize, value: u64) {
        if i >= self.len {
            return;
        }
        let b = self.block_of_line(i);
        let off = i - self.block_line(b);
        let slot = &mut self.blocks[b][off];
        let delta = value as i64 - *slot as i64;
        *slot = value;
        self.total = (self.total as i64 + delta) as u64;
        Self::tree_add(&mut self.bit, b, delta);
    }

    fn insert_at(&mut self, i: usize, values: impl Iterator<Item = u64>) {
        let values: Vec<u64> = values.collect();
        if values.is_empty() {
            return;
        }
        let i = i.min(self.len);
        let added: u64 = values.iter().map(|v| *v as u64).sum();
        let empty = self.blocks.is_empty();
        if empty {
            self.blocks.push(Vec::new());
        }
        let b = self.block_of_line(i);
        let off = i - self.block_line(b);
        for (j, v) in values.iter().enumerate() {
            self.blocks[b].insert(off + j, *v);
        }
        self.len += values.len();
        self.total += added;
        if self.blocks[b].len() > 2 * COUNT_BLOCK_LINES {
            let tail = self.blocks[b].split_off(COUNT_BLOCK_LINES);
            self.blocks.insert(b + 1, tail);
            self.rebuild();
        } else if !empty {
            Self::tree_add(&mut self.bit, b, added as i64);
            Self::tree_add(&mut self.sbit, b, values.len() as i64);
        } else {
            self.rebuild();
        }
    }

    fn remove_range(&mut self, range: std::ops::Range<usize>) {
        let s = range.start.min(self.len);
        let e = range.end.min(self.len).max(s);
        if s == e {
            return;
        }
        let bs = self.block_of_line(s);
        let be = self.block_of_line(e - 1);
        let mut vals: Vec<u64> = Vec::new();
        let mut removed: u64 = 0;
        for b in bs..=be {
            let base = self.block_line(b);
            for (j, v) in self.blocks[b].iter().enumerate() {
                let gi = base + j;
                if gi < s || gi >= e {
                    vals.push(*v);
                } else {
                    removed += *v as u64;
                }
            }
        }
        self.len -= e - s;
        self.total -= removed;
        let chunks: Vec<Vec<u64>> = vals.chunks(COUNT_BLOCK_LINES).map(|c| c.to_vec()).collect();
        self.blocks.splice(bs..=be, chunks);
        self.rebuild();
    }

    /// Sum of values in `[0, i)`.
    fn prefix(&self, i: usize) -> u64 {
        let i = i.min(self.len);
        if i == 0 {
            return 0;
        }
        let b = self.block_of_line(i);
        let off = i - self.block_line(b);
        Self::tree_prefix(&self.bit, b)
            + self.blocks[b][..off].iter().map(|v| *v as u64).sum::<u64>()
    }

    /// `(index, remainder)` such that `prefix(index) <= target <
    /// prefix(index + 1)`. `find(total) == (len, 0)`.
    fn find(&self, target: u64) -> (usize, u64) {
        if target >= self.total {
            return (self.len, target - self.total);
        }
        let b = fenwick_find(&self.bit, target);
        let mut rem = target - Self::tree_prefix(&self.bit, b);
        let mut line = self.block_line(b);
        for &v in &self.blocks[b] {
            if rem < v as u64 {
                return (line, rem);
            }
            rem -= v as u64;
            line += 1;
        }
        (line, rem)
    }
}

/// Number of UTF-8 leading bytes in `bytes` (chars, for valid
/// UTF-8): every byte that is not a continuation (`10xxxxxx`).
/// SWAR: per byte, `masked` holds the top two bits; a continuation
/// byte is where `masked ^ 0x80..` has a zero byte.
fn count_leading(bytes: &[u8]) -> u64 {
    let mut cont = 0usize;
    let mut chunks = bytes.chunks_exact(8);
    for c in &mut chunks {
        let w = u64::from_le_bytes(c.try_into().unwrap());
        let y = (w & 0xC0C0_C0C0_C0C0_C0C0) ^ 0x8080_8080_8080_8080;
        let eq = y.wrapping_sub(0x0101_0101_0101_0101) & !y & 0x8080_8080_8080_8080;
        cont += eq.count_ones() as usize;
    }
    cont += chunks
        .remainder()
        .iter()
        .filter(|b| **b & 0xC0 == 0x80)
        .count();
    (bytes.len() - cont) as u64
}

/// Per-line char counts (`+1` each) over a whole table, in one
/// sequential windowed pass.
fn counts_from_table(table: &PieceTable) -> Vec<u64> {
    let mut out = Vec::new();
    let mut cur: u64 = 0;
    let mut pos = 0usize;
    while pos < table.len() {
        let end = (pos + 65_536).min(table.len());
        let win = table.range_bytes(pos, end);
        let mut start = 0usize;
        while let Some(nl) = crate::largefile::next_newline(&win, start) {
            cur += count_leading(&win[start..nl]);
            out.push(cur + 1);
            cur = 0;
            start = nl + 1;
        }
        cur += count_leading(&win[start..]);
        pos = end;
    }
    out.push(cur + 1);
    out
}

pub struct TextBuffer {
    table: PieceTable,
    lines: PieceLines,
    /// Char count per line (`+1`), block-indexed with Fenwick trees,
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
            LineCounts::from_values(text.split('\n').map(|l| l.chars().count() as u64 + 1));
        debug_assert_eq!(counts.len(), lines.line_count());
        Self {
            table,
            lines,
            counts,
        }
    }

    /// Buffer over an existing byte source without copying it
    /// (a memory-mapped file): the piece table keeps the source
    /// immutable and applies edits in its add buffer, so a
    /// multi-gigabyte file costs index + counts, not RAM. Char
    /// counts use leading-byte counting, which matches valid
    /// UTF-8 exactly; for invalid bytes it is an approximation
    /// (the buffer is lossy there anyway).
    pub fn from_source(source: Arc<dyn ByteSource>) -> Self {
        let table = PieceTable::new(source);
        let lines = table.lines();
        let counts = LineCounts::from_values(counts_from_table(&table).into_iter());
        debug_assert_eq!(counts.len(), lines.line_count());
        Self {
            table,
            lines,
            counts,
        }
    }

    /// Current byte length of the buffer content.
    pub fn byte_len(&self) -> usize {
        self.table.len()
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

    /// Add-buffer size (what a journal backup of this buffer
    /// would write; see [`TextBuffer::write_journal_to`]).
    pub fn journal_add_len(&self) -> usize {
        self.table.journal_add_len()
    }

    /// Stream a journal backup (piece list + add buffer) instead
    /// of the full text: replaying it over the same mapped source
    /// restores the edited text (see [`TextBuffer::restore_journal`]).
    pub fn write_journal_to(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        self.table.write_journal(w)
    }

    /// Replay a journal backup over this buffer's source,
    /// rebuilding the line index/counts. False when the journal
    /// does not match this buffer's original bytes.
    pub fn restore_journal(&mut self, bytes: &[u8]) -> bool {
        if !self.table.apply_journal(bytes) {
            return false;
        }
        self.lines = self.table.lines();
        self.counts = LineCounts::from_values(counts_from_table(&self.table).into_iter());
        debug_assert_eq!(self.counts.len(), self.lines.line_count());
        true
    }

    pub fn line_count(&self) -> usize {
        // The count index and the byte line index are updated
        // together; the count index is the authority for the count
        // used by positions.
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

    /// Streaming check for characters outside ISO-8859-1, without
    /// materializing a mapped document. In valid UTF-8, only a lead
    /// byte >= 0xC4 can encode a char above U+00FF (0xC2/0xC3 lead
    /// U+0080..U+00FF; continuation bytes are < 0xC0).
    pub fn has_non_latin1(&self) -> bool {
        struct Scan(bool);
        impl std::io::Write for Scan {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0 |= data.iter().any(|&b| b >= 0xC4);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut scan = Scan(false);
        let _ = self.write_to(&mut scan);
        scan.0
    }

    /// Streaming document statistics (lines, words, chars) over the
    /// piece table without materializing the text.
    pub fn stats(&self) -> crate::document::TextStats {
        struct Counter {
            lines: usize,
            words: usize,
            chars: usize,
            chars_no_spaces: usize,
            in_word: bool,
            pending: Vec<u8>,
        }
        impl Counter {
            fn feed_char(&mut self, c: char) {
                self.chars += 1;
                if c.is_whitespace() {
                    self.in_word = false;
                } else {
                    self.chars_no_spaces += 1;
                    if !self.in_word {
                        self.words += 1;
                        self.in_word = true;
                    }
                }
            }
            fn feed_str(&mut self, s: &str) {
                for c in s.chars() {
                    self.feed_char(c);
                }
            }
        }
        impl std::io::Write for Counter {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.lines += data.iter().filter(|b| **b == b'\n').count();
                let mut buf = std::mem::take(&mut self.pending);
                buf.extend_from_slice(data);
                let mut start = 0usize;
                while start < buf.len() {
                    match std::str::from_utf8(&buf[start..]) {
                        Ok(s) => {
                            self.feed_str(s);
                            start = buf.len();
                        }
                        Err(e) => {
                            let valid = e.valid_up_to();
                            if valid > 0 {
                                let s = std::str::from_utf8(&buf[start..start + valid])
                                    .expect("valid prefix");
                                self.feed_str(s);
                                start += valid;
                            } else if let Some(len) = e.error_len() {
                                self.feed_char('\u{FFFD}');
                                start += len;
                            } else {
                                break;
                            }
                        }
                    }
                }
                self.pending = buf[start..].to_vec();
                Ok(data.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut counter = Counter {
            lines: 1,
            words: 0,
            chars: 0,
            chars_no_spaces: 0,
            in_word: false,
            pending: Vec::new(),
        };
        let _ = self.write_to(&mut counter);
        if !counter.pending.is_empty() {
            // A truncated UTF-8 sequence at EOF is one replacement
            // character in the lossy text.
            counter.feed_char('\u{FFFD}');
        }
        crate::document::TextStats {
            lines: counter.lines,
            words: counter.words,
            chars: counter.chars,
            chars_no_spaces: counter.chars_no_spaces,
        }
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
            self.counts.set(line, (prefix + char_len(first) + 1) as u64);
            // Insert one node per new line; the trailing suffix
            // belongs to the last inserted line.
            let added = rest.split('\n').count();
            let mut parts = rest.split('\n');
            let values = (0..added).map(|k| {
                let n = char_len(parts.next().unwrap_or("")) as u64 + 1;
                if k + 1 == added {
                    n + suffix as u64
                } else {
                    n
                }
            });
            self.counts.insert_at(line + 1, values);
        } else {
            // No newline: one update, the suffix stays on the line.
            self.counts
                .set(line, (prefix + char_len(first) + suffix + 1) as u64);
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
        self.counts.set(p, (prefix + suffix + 1) as u64);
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
    fn streaming_stats_match_text_stats() {
        let text: String = (0..5000)
            .map(|i| format!("héllo 日本語 line {i}\twords\n"))
            .collect();
        let mut b = TextBuffer::from_text(&text);
        b.insert(Pos::new(0, 1), "splice é ");
        b.delete(Pos::new(100, 2), Pos::new(120, 5));
        let expected = crate::document::text_stats(&b.to_text());
        assert_eq!(b.stats(), expected);
        // Invalid bytes and a truncated sequence at EOF count as
        // replacement characters like the lossy text.
        for raw in [
            b"a\xFF\xFEb\n".to_vec(),
            vec![b'a'; 70_000],
            b"ok \xF0\x9F\x98".to_vec(),
        ] {
            let b = TextBuffer::from_source(Arc::new(raw));
            assert_eq!(b.stats(), crate::document::text_stats(&b.to_text()));
        }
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
    fn count_leading_matches_naive() {
        let mut seed = 7u64;
        let mut rnd = move || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as u8
        };
        for len in [0usize, 1, 7, 8, 9, 63, 64, 65, 1000] {
            let bytes: Vec<u8> = (0..len).map(|_| rnd()).collect();
            let want = bytes.iter().filter(|b| **b & 0xC0 != 0x80).count() as u64;
            assert_eq!(count_leading(&bytes), want, "len {len}");
        }
        let all: Vec<u8> = (0..=255u8).collect();
        let want = all.iter().filter(|b| **b & 0xC0 != 0x80).count() as u64;
        assert_eq!(count_leading(&all), want);
    }

    #[test]
    fn from_source_matches_from_text() {
        let text = "héllo\nwörld\n日本語テキスト\nlast";
        let mut a = TextBuffer::from_text(text);
        let mut b = TextBuffer::from_source(Arc::new(text.as_bytes().to_vec()));
        assert_eq!(b.line_count(), a.line_count());
        assert_eq!(b.char_count(), a.char_count());
        assert_eq!(b.byte_len(), text.len());
        for i in 0..a.line_count() {
            assert_eq!(b.line(i), a.line(i), "line {i}");
            assert_eq!(b.line_len(i), a.line_len(i), "len {i}");
        }
        for off in 0..=a.char_count() {
            assert_eq!(b.pos_at(off), a.pos_at(off), "pos_at {off}");
            assert_eq!(b.offset(b.pos_at(off)), off, "offset {off}");
        }
        let p1 = a.insert(Pos::new(1, 2), "X\nY");
        let p2 = b.insert(Pos::new(1, 2), "X\nY");
        assert_eq!(p1, p2);
        assert_eq!(b.to_text(), a.to_text());
        a.delete(a.pos_at(3), a.pos_at(9));
        b.delete(b.pos_at(3), b.pos_at(9));
        assert_eq!(b.to_text(), a.to_text());
        assert_eq!(b.char_count(), a.char_count());
        // Invalid bytes: still splits lines by \n without panicking.
        let bad = TextBuffer::from_source(Arc::new(vec![0xFF, 0xFE, b'a', 0, b'\n', 0xC3]));
        assert_eq!(bad.line_count(), 2);
    }

    #[test]
    fn journal_round_trip_and_rejection() {
        let text = "alpha\nbeta\ngamma\ndelta\n";
        let mut b = TextBuffer::from_source(Arc::new(text.as_bytes().to_vec()));
        b.insert(Pos::new(1, 0), "X\n");
        b.delete(b.pos_at(5), b.pos_at(9));
        let edited = b.to_text();
        let mut journal = Vec::new();
        b.write_journal_to(&mut journal).unwrap();
        assert!(journal.starts_with(crate::piece_table::JOURNAL_MAGIC));
        // Replay over the same source restores the edited text.
        let mut c = TextBuffer::from_source(Arc::new(text.as_bytes().to_vec()));
        assert!(c.restore_journal(&journal));
        assert_eq!(c.to_text(), edited);
        assert_eq!(c.line_count(), b.line_count());
        // A different original (same length, changed bytes in the
        // fingerprinted window) is rejected, buffer untouched.
        let other = "alpha\nbeta\ngAMMA\ndelta\n";
        let mut d = TextBuffer::from_source(Arc::new(other.as_bytes().to_vec()));
        assert!(!d.restore_journal(&journal));
        assert_eq!(d.to_text(), other);
        // A different length is rejected too.
        let mut e = TextBuffer::from_source(Arc::new(b"short\n".to_vec()));
        assert!(!e.restore_journal(&journal));
        // Truncated / garbage journals are rejected without panic.
        let mut f = TextBuffer::from_source(Arc::new(text.as_bytes().to_vec()));
        assert!(!f.restore_journal(&journal[..journal.len() / 2]));
        assert!(!f.restore_journal(b"not a journal"));
        assert_eq!(f.to_text(), text);
    }

    #[test]
    fn line_counts_multi_block_insert_and_remove() {
        // A newline inserted into a middle block grows it past the
        // fixed block size: positions must still map correctly.
        let n = 5000usize;
        let mut t = LineCounts::from_values((0..n).map(|_| 2));
        let mut model: Vec<u64> = vec![2; n];
        t.insert_at(10, [7, 7].into_iter());
        model.splice(10..10, [7, 7]);
        assert_eq!(t.len(), model.len());
        for i in [
            0usize, 9, 10, 11, 12, 1023, 1024, 1025, 1026, 2048, 3000, 4999, 5001,
        ] {
            assert_eq!(t.get(i), model[i], "get {i}");
        }
        for i in [0usize, 10, 1024, 1025, 4000, model.len()] {
            let want: u64 = model[..i].iter().map(|v| *v as u64).sum();
            assert_eq!(t.prefix(i), want, "prefix {i}");
        }
        let total: u64 = model.iter().map(|v| *v as u64).sum();
        for off in [0u64, 15, 2049, 4000, total - 1] {
            let (line, rem) = t.find(off);
            let base: u64 = model[..line].iter().map(|v| *v as u64).sum();
            assert_eq!(base + rem, off, "find {off} -> {line}+{rem}");
        }
        // Removing a range that spans blocks keeps the rest valid.
        t.remove_range(1000..3000);
        model.drain(1000..3000);
        assert_eq!(t.len(), model.len());
        for i in [0usize, 999, 1000, 1001, 2000, model.len() - 1] {
            assert_eq!(t.get(i), model[i], "get after remove {i}");
        }
        assert_eq!(t.total(), model.iter().map(|v| *v as u64).sum::<u64>());
    }

    #[test]
    fn line_counts_accept_lines_longer_than_u32() {
        let big = (u32::MAX as u64) + 4096;
        let t = LineCounts::from_values([big, 2].into_iter());
        assert_eq!(t.get(0), big);
        assert_eq!(t.total(), big + 2);
        assert_eq!(t.find(big - 1), (0, big - 1));
        assert_eq!(t.find(big), (1, 0));
    }

    #[test]
    fn line_counts_index_matches_vec_model() {
        let mut t = LineCounts::new();
        let mut model: Vec<u64> = Vec::new();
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
                    let vals: Vec<u64> = (0..k).map(|_| (rnd(5) + 1) as u64).collect();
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
                    let v = (rnd(5) + 1) as u64;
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
