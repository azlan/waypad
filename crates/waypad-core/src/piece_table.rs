//! Piece table: editable text over an immutable byte source.
//!
//! The original bytes are never copied or mutated (a memory-mapped
//! large file plugs in as a [`ByteSource`]); edits append to a small
//! in-memory buffer and are represented as pieces pointing into
//! either buffer. This is the storage model that will let a
//! multi-gigabyte document be edited without loading it into RAM.

use std::sync::Arc;

/// Random-access immutable bytes (a mapped file, a vec, ...).
/// `slice` may decode on demand (a transcoding source owns its
/// decoded window), hence `Cow` rather than a borrowed slice.
pub trait ByteSource: Send + Sync {
    fn len(&self) -> usize;
    fn slice(&self, start: usize, end: usize) -> std::borrow::Cow<'_, [u8]>;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl ByteSource for Vec<u8> {
    fn len(&self) -> usize {
        Vec::len(self)
    }
    fn slice(&self, start: usize, end: usize) -> std::borrow::Cow<'_, [u8]> {
        let s = start.min(self.len());
        let e = end.min(self.len()).max(s);
        std::borrow::Cow::Borrowed(&self[s..e])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Buf {
    Original,
    Add,
}

/// Magic prefix of a piece-table journal backup (see
/// [`PieceTable::write_journal`]): a mapped document's unsaved
/// edits backed up as piece metadata + the add buffer only, so a
/// multi-gigabyte file never has to be rewritten wholesale.
pub const JOURNAL_MAGIC: &[u8] = b"waypad-piece-journal-v1\n";

/// Cheap fingerprint of the original source (length plus the
/// first and last 1 MiB): a journal is replayed only when the
/// file on disk is still the bytes it was taken against.
fn orig_fingerprint(src: &dyn ByteSource) -> u64 {
    const WINDOW: usize = 1 << 20;
    let n = src.len();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |b: u8| {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for b in n.to_le_bytes() {
        mix(b);
    }
    for &b in src.slice(0, n.min(WINDOW)).iter() {
        mix(b);
    }
    for &b in src.slice(n.saturating_sub(WINDOW), n).iter() {
        mix(b);
    }
    h
}

#[derive(Clone, Copy, Debug)]
struct Piece {
    buf: Buf,
    start: usize,
    len: usize,
}

pub struct PieceTable {
    original: Arc<dyn ByteSource>,
    add: Vec<u8>,
    pieces: Vec<Piece>,
    len: usize,
}

impl PieceTable {
    pub fn new(original: Arc<dyn ByteSource>) -> Self {
        let n = original.len();
        let pieces = if n == 0 {
            Vec::new()
        } else {
            vec![Piece {
                buf: Buf::Original,
                start: 0,
                len: n,
            }]
        };
        Self {
            original,
            add: Vec::new(),
            pieces,
            len: n,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of pieces (fragmentation; tests and diagnostics).
    pub fn piece_count(&self) -> usize {
        self.pieces.len()
    }

    /// Window of a piece (chunked readers use this so a
    /// transcoding source never has to decode a whole piece —
    /// initially the entire mapped file — at once).
    fn piece_slice(&self, p: &Piece, s: usize, e: usize) -> std::borrow::Cow<'_, [u8]> {
        match p.buf {
            Buf::Original => self.original.slice(p.start + s, p.start + e),
            Buf::Add => std::borrow::Cow::Borrowed(&self.add[p.start + s..p.start + e]),
        }
    }

    fn piece_bytes(&self, p: &Piece) -> std::borrow::Cow<'_, [u8]> {
        self.piece_slice(p, 0, p.len)
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len);
        for p in &self.pieces {
            let mut s = 0;
            while s < p.len {
                let e = (s + 65_536).min(p.len);
                out.extend_from_slice(&self.piece_slice(p, s, e));
                s = e;
            }
        }
        out
    }

    /// Write the text piece by piece (never materializing it).
    pub fn write_to(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        for p in &self.pieces {
            let mut s = 0;
            while s < p.len {
                let e = (s + 65_536).min(p.len);
                w.write_all(&self.piece_slice(p, s, e))?;
                s = e;
            }
        }
        Ok(())
    }

    /// Write the text with every `\n` replaced by `nl` (streamed).
    pub fn write_with_newline(
        &self,
        w: &mut impl std::io::Write,
        nl: &[u8],
    ) -> std::io::Result<()> {
        if nl == b"\n" {
            return self.write_to(w);
        }
        for p in &self.pieces {
            let mut s = 0;
            while s < p.len {
                let e = (s + 65_536).min(p.len);
                let bytes = self.piece_slice(p, s, e);
                let mut start = 0;
                for (i, b) in bytes.iter().enumerate() {
                    if *b == b'\n' {
                        w.write_all(&bytes[start..i])?;
                        w.write_all(nl)?;
                        start = i + 1;
                    }
                }
                w.write_all(&bytes[start..])?;
                s = e;
            }
        }
        Ok(())
    }

    /// Bytes in the add buffer (the part a journal backup writes).
    pub fn journal_add_len(&self) -> usize {
        self.add.len()
    }

    /// Write a journal backup: header (original length +
    /// fingerprint), the piece list, then the add buffer. Replay
    /// with [`PieceTable::apply_journal`] over the same original
    /// source; a changed original is rejected there.
    pub fn write_journal(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        w.write_all(JOURNAL_MAGIC)?;
        w.write_all(&(self.original.len() as u64).to_le_bytes())?;
        w.write_all(&orig_fingerprint(self.original.as_ref()).to_le_bytes())?;
        w.write_all(&(self.add.len() as u64).to_le_bytes())?;
        w.write_all(&(self.pieces.len() as u64).to_le_bytes())?;
        for p in &self.pieces {
            w.write_all(&[p.buf as u8])?;
            w.write_all(&(p.start as u64).to_le_bytes())?;
            w.write_all(&(p.len as u64).to_le_bytes())?;
        }
        w.write_all(&self.add)
    }

    /// Replay a journal written by [`PieceTable::write_journal`]
    /// over this table's original source. Returns false (leaving
    /// the table unchanged) when the journal is corrupt or was
    /// taken against different original bytes.
    pub fn apply_journal(&mut self, bytes: &[u8]) -> bool {
        fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
            bytes
                .get(at..at + 8)
                .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
        }
        let Some(rest) = bytes.strip_prefix(JOURNAL_MAGIC) else {
            return false;
        };
        let (Some(orig_len), Some(print), Some(add_len), Some(n_pieces)) = (
            u64_at(rest, 0),
            u64_at(rest, 8),
            u64_at(rest, 16),
            u64_at(rest, 24),
        ) else {
            return false;
        };
        if orig_len as usize != self.original.len()
            || print != orig_fingerprint(self.original.as_ref())
        {
            return false;
        }
        let pieces_at = JOURNAL_MAGIC.len() + 32;
        let Some(add_at) = (n_pieces as usize)
            .checked_mul(17)
            .and_then(|n| pieces_at.checked_add(n))
        else {
            return false;
        };
        let Some(add) = bytes.get(add_at..) else {
            return false;
        };
        if add.len() as u64 != add_len {
            return false;
        }
        let mut pieces = Vec::with_capacity(n_pieces.min(1 << 20) as usize);
        let mut total: u64 = 0;
        for i in 0..n_pieces as usize {
            let at = pieces_at + i * 17;
            let (Some(&tag), Some(start), Some(len)) =
                (bytes.get(at), u64_at(bytes, at + 1), u64_at(bytes, at + 9))
            else {
                return false;
            };
            let buf = match tag {
                0 => Buf::Original,
                1 => Buf::Add,
                _ => return false,
            };
            let bound = match buf {
                Buf::Original => orig_len,
                Buf::Add => add_len,
            };
            if start.checked_add(len).map_or(true, |end| end > bound) {
                return false;
            }
            total = total.checked_add(len).unwrap_or(u64::MAX);
            pieces.push(Piece {
                buf,
                start: start as usize,
                len: len as usize,
            });
        }
        self.pieces = pieces;
        self.add = add.to_vec();
        self.len = total.min(usize::MAX as u64) as usize;
        true
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes()).into_owned()
    }

    /// `(piece index, offset inside it)` for a global offset.
    fn locate(&self, at: usize) -> (usize, usize) {
        let mut rem = at;
        for (i, p) in self.pieces.iter().enumerate() {
            if rem <= p.len {
                return (i, rem);
            }
            rem -= p.len;
        }
        (
            self.pieces.len().saturating_sub(1),
            self.pieces.last().map(|p| p.len).unwrap_or(0),
        )
    }

    /// Index of the piece containing `at` (or `pieces.len()` at the end).
    fn piece_at(&self, at: usize) -> usize {
        if at >= self.len {
            return self.pieces.len();
        }
        let mut rem = at;
        for (i, p) in self.pieces.iter().enumerate() {
            if rem < p.len {
                return i;
            }
            rem -= p.len;
        }
        self.pieces.len()
    }

    /// Make `at` a piece boundary (splitting a piece if needed).
    fn split_at(&mut self, at: usize) {
        if at == 0 || at >= self.len {
            return;
        }
        let (i, off) = self.locate(at);
        let p = self.pieces[i];
        if off == 0 || off == p.len {
            return;
        }
        self.pieces[i].len = off;
        self.pieces.insert(
            i + 1,
            Piece {
                buf: p.buf,
                start: p.start + off,
                len: p.len - off,
            },
        );
    }

    pub fn insert(&mut self, at: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        let at = at.min(self.len);
        self.split_at(at);
        let start = self.add.len();
        self.add.extend_from_slice(text.as_bytes());
        let idx = self.piece_at(at);
        self.pieces.insert(
            idx,
            Piece {
                buf: Buf::Add,
                start,
                len: text.len(),
            },
        );
        self.len += text.len();
        self.coalesce(idx);
    }

    pub fn delete(&mut self, at: usize, len: usize) {
        let at = at.min(self.len);
        let len = len.min(self.len - at);
        if len == 0 {
            return;
        }
        self.split_at(at);
        self.split_at(at + len);
        let mut i = self.piece_at(at);
        let mut rem = len;
        while rem > 0 && i < self.pieces.len() {
            let plen = self.pieces[i].len;
            if plen <= rem {
                self.pieces.remove(i);
                rem -= plen;
            } else {
                self.pieces[i].start += rem;
                self.pieces[i].len -= rem;
                rem = 0;
            }
        }
        self.len -= len;
        if self.pieces.is_empty() {
            self.pieces.clear();
        }
    }

    pub fn insert_str(&mut self, at: usize, text: &str) {
        self.insert(at, text);
    }

    /// Merge adjacent pieces from the same buffer when contiguous.
    fn coalesce(&mut self, at: usize) {
        if at > 0 && at < self.pieces.len() {
            let (a, b) = (self.pieces[at - 1], self.pieces[at]);
            if a.buf == b.buf && a.start + a.len == b.start {
                self.pieces[at - 1].len += b.len;
                self.pieces.remove(at);
            }
        }
    }
}

/// Lines per index block (mirrors `largefile::LINE_BLOCK_LINES`).
const BLOCK_LINES: usize = 1024;

/// Chunked line index over a [`PieceTable`]: `(line, byte)` block
/// starts roughly every `BLOCK_LINES` lines, so the index is
/// O(lines / BLOCK_LINES) instead of O(lines), and an edit only
/// rescans from its block until it resyncs with a shifted old
/// block start (bounded by the edit size plus a block or two).
/// Lookups scan at most a block span of bytes.
#[derive(Clone, Debug)]
pub struct PieceLines {
    /// `(first line, byte offset)` per block, ascending.
    blocks: Vec<(usize, usize)>,
    lines: usize,
    len: usize,
}

/// Forward newline scanner over table bytes in fixed windows, so
/// block scans never materialize more than a window.
struct LineScanner<'a> {
    table: &'a PieceTable,
    buf: Vec<u8>,
    base: usize,
    pos: usize,
}

impl<'a> LineScanner<'a> {
    fn new(table: &'a PieceTable, from: usize) -> Self {
        let from = from.min(table.len());
        let end = (from + 65_536).min(table.len());
        Self {
            table,
            buf: table.range_bytes(from, end),
            base: from,
            pos: from,
        }
    }

    /// Byte offset of the next `\n` at or after the cursor.
    fn next_newline(&mut self) -> Option<usize> {
        loop {
            let start = self.pos - self.base;
            if start >= self.buf.len() {
                if self.base + self.buf.len() >= self.table.len() {
                    return None;
                }
                self.base += self.buf.len();
                let end = (self.base + 65_536).min(self.table.len());
                self.buf = self.table.range_bytes(self.base, end);
                continue;
            }
            match crate::largefile::next_newline(&self.buf, start) {
                Some(rel) => {
                    self.pos = self.base + rel + 1;
                    return Some(self.base + rel);
                }
                None => self.pos = self.base + self.buf.len(),
            }
        }
    }
}

impl PieceTable {
    pub fn lines(&self) -> PieceLines {
        let mut blocks = vec![(0usize, 0usize)];
        let mut lines = 1usize;
        let mut off = 0usize;
        for p in &self.pieces {
            let mut s = 0usize;
            while s < p.len {
                let e = (s + 65_536).min(p.len);
                let bytes = self.piece_slice(p, s, e);
                let mut pos = 0usize;
                while let Some(nl) = crate::largefile::next_newline(&bytes, pos) {
                    lines += 1;
                    if lines % BLOCK_LINES == 1 {
                        blocks.push((lines - 1, off + s + nl + 1));
                    }
                    pos = nl + 1;
                }
                s = e;
            }
            off += p.len;
        }
        PieceLines {
            blocks,
            lines,
            len: self.len,
        }
    }

    /// Copy an arbitrary byte range across pieces.
    pub fn range_bytes(&self, start: usize, end: usize) -> Vec<u8> {
        let start = start.min(self.len);
        let end = end.min(self.len).max(start);
        let mut out = Vec::with_capacity(end - start);
        let mut off = 0usize;
        for p in &self.pieces {
            let p_end = off + p.len;
            if p_end <= start {
                off = p_end;
                continue;
            }
            if off >= end {
                break;
            }
            let s = start.max(off) - off;
            let e = end.min(p_end) - off;
            out.extend_from_slice(&self.piece_slice(p, s, e));
            off = p_end;
        }
        out
    }
}

impl PieceLines {
    /// Last block whose first line is `<= line`.
    fn block_for_line(&self, line: usize) -> usize {
        self.blocks
            .partition_point(|&(l, _)| l <= line)
            .saturating_sub(1)
    }

    /// Last block whose byte offset is `<= at`.
    fn block_for_byte(&self, at: usize) -> usize {
        self.blocks
            .partition_point(|&(_, b)| b <= at)
            .saturating_sub(1)
    }

    /// Byte offset of `line`'s start, scanning from its block start.
    fn line_start(&self, table: &PieceTable, line: usize) -> usize {
        if line >= self.lines {
            return self.len;
        }
        let b = self.block_for_line(line);
        let (bl, bb) = self.blocks[b];
        if bl == line {
            return bb;
        }
        let mut scanner = LineScanner::new(table, bb);
        let mut pos = bb;
        for _ in bl..line {
            match scanner.next_newline() {
                Some(nl) => pos = nl + 1,
                None => return self.len,
            }
        }
        pos
    }

    pub fn line_count(&self) -> usize {
        self.lines
    }

    /// Index of the line containing byte offset `at`.
    pub fn line_at_byte(&self, table: &PieceTable, at: usize) -> usize {
        let at = at.min(self.len);
        let b = self.block_for_byte(at);
        let (bl, bb) = self.blocks[b];
        let mut scanner = LineScanner::new(table, bb);
        let mut line = bl;
        while let Some(nl) = scanner.next_newline() {
            if nl >= at {
                break;
            }
            line += 1;
        }
        line
    }

    /// Byte range of a line including its newline (if any).
    pub fn byte_range(&self, table: &PieceTable, line: usize) -> (usize, usize) {
        if line >= self.lines {
            return (self.len, self.len);
        }
        let s = self.line_start(table, line);
        let e = self.line_start(table, line + 1);
        (s.min(self.len), e.min(self.len))
    }

    /// Line text without the trailing newline.
    pub fn line(&self, table: &PieceTable, line: usize) -> Vec<u8> {
        let (s, e) = self.byte_range(table, line);
        let mut bytes = table.range_bytes(s, e);
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        bytes
    }

    pub fn line_str(&self, table: &PieceTable, line: usize) -> String {
        String::from_utf8_lossy(&self.line(table, line)).into_owned()
    }

    /// Rebuild the affected region after the table was edited at
    /// `at` (bytes `[at, at+removed_len)` replaced by `inserted`;
    /// `removed_newlines` counts `\n` in the removed bytes).
    /// Rescans from the block containing `at` until it resyncs
    /// with a shifted old block start, then adopts the remaining
    /// shifted block starts verbatim.
    fn apply_edit(
        &mut self,
        table: &PieceTable,
        at: usize,
        removed_len: usize,
        inserted: &str,
        removed_newlines: usize,
    ) {
        let at = at.min(self.len);
        let removed_len = removed_len.min(self.len - at);
        let delta_len = inserted.len() as i64 - removed_len as i64;
        let delta_lines = inserted.matches('\n').count() as i64 - removed_newlines as i64;
        let b = self.block_for_byte(at);
        // Surviving later blocks, mapped into new coordinates.
        let mut cand: Vec<(usize, usize)> = Vec::new();
        for &(ol, ob) in &self.blocks[b + 1..] {
            if ob >= at + removed_len {
                cand.push((
                    (ol as i64 + delta_lines) as usize,
                    (ob as i64 + delta_len) as usize,
                ));
            }
        }
        let mut blocks: Vec<(usize, usize)> = self.blocks[..=b].to_vec();
        let edit_end_new = at + inserted.len();
        let mut scanner = LineScanner::new(table, self.blocks[b].1);
        let mut pos = self.blocks[b].1;
        let mut line = self.blocks[b].0;
        let mut since = 0usize;
        let mut ci = 0usize;
        while let Some(nl) = scanner.next_newline() {
            pos = nl + 1;
            line += 1;
            since += 1;
            if ci < cand.len() && pos == cand[ci].1 && pos >= edit_end_new {
                debug_assert_eq!(line, cand[ci].0, "resync line mismatch");
                blocks.extend_from_slice(&cand[ci..]);
                ci = cand.len();
                break;
            }
            if since >= BLOCK_LINES {
                blocks.push((line, pos));
                since = 0;
            }
        }
        let _ = ci;
        self.blocks = blocks;
        self.lines = (self.lines as i64 + delta_lines) as usize;
        self.len = table.len();
    }

    /// Update after `table.insert(at, text)` was applied.
    pub fn apply_insert(&mut self, table: &PieceTable, at: usize, text: &str) {
        self.apply_edit(table, at, 0, text, 0);
    }

    /// Update after `table.delete(at, len)` was applied;
    /// `removed_newlines` is the `\n` count of the deleted bytes
    /// (from the pre-edit index: `line_at_byte(at+len) -
    /// line_at_byte(at)`).
    pub fn apply_delete(
        &mut self,
        table: &PieceTable,
        at: usize,
        len: usize,
        removed_newlines: usize,
    ) {
        self.apply_edit(table, at, len, "", removed_newlines);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> PieceTable {
        PieceTable::new(Arc::new(text.as_bytes().to_vec()))
    }

    #[test]
    fn insert_and_delete() {
        let mut t = table("hello world");
        assert_eq!(t.len(), 11);
        t.insert(5, ",");
        assert_eq!(t.text(), "hello, world");
        t.delete(0, 7);
        assert_eq!(t.text(), "world");
        t.insert(0, "big ");
        assert_eq!(t.text(), "big world");
        t.delete(0, t.len());
        assert!(t.is_empty());
        t.insert(0, "back");
        assert_eq!(t.text(), "back");
    }

    #[test]
    fn empty_source() {
        let mut t = table("");
        assert!(t.is_empty());
        t.insert(0, "abc");
        assert_eq!(t.text(), "abc");
        assert_eq!(t.piece_count(), 1);
    }

    #[test]
    fn random_ops_match_string_model() {
        let base = "the quick brown fox jumps over the lazy dog";
        let mut t = table(base);
        let mut model = base.to_string();
        let mut seed: u64 = 0x2545F4914F6CDD1D;
        let mut rnd = |n: usize| -> usize {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as usize) % n.max(1)
        };
        for step in 0..300 {
            if model.is_empty() || rnd(3) != 0 {
                let at = rnd(model.len() + 1);
                let word = ["a", "XY", "hello", " ", "\\n", "zz"][rnd(6)];
                t.insert(at, word);
                model.insert_str(at, word);
            } else {
                let at = rnd(model.len());
                let n = rnd(model.len() - at) + 1;
                t.delete(at, n);
                model.replace_range(at..at + n, "");
            }
            assert_eq!(t.text(), model, "step {step}");
            assert_eq!(t.len(), model.len(), "step {step}");
        }
    }

    #[test]
    fn streams_pieces() {
        let mut t = table("hello\nworld");
        t.insert(5, ",");
        let mut out = Vec::new();
        t.write_to(&mut out).unwrap();
        assert_eq!(out, t.bytes());
        let mut crlf = Vec::new();
        t.write_with_newline(&mut crlf, b"\r\n").unwrap();
        assert_eq!(String::from_utf8(crlf).unwrap(), "hello,\r\nworld");
        let mut lf = Vec::new();
        t.write_with_newline(&mut lf, b"\n").unwrap();
        assert_eq!(lf, t.bytes());
    }

    #[test]
    fn lines_over_pieces() {
        let mut t = table("one\ntwo\nthree");
        let lines = t.lines();
        assert_eq!(lines.line_count(), 3);
        assert_eq!(lines.line_str(&t, 0), "one");
        assert_eq!(lines.line_str(&t, 1), "two");
        assert_eq!(lines.line_str(&t, 2), "three");
        assert_eq!(lines.byte_range(&t, 1), (4, 8));
        // Insert in the middle of line 1: the index is rebuilt from the
        // pieces and still lines up.
        t.insert(5, "XY");
        let lines = t.lines();
        assert_eq!(lines.line_str(&t, 1), "tXYwo");
        assert_eq!(lines.line_str(&t, 2), "three");
        // Delete the first line.
        t.delete(0, 4);
        let lines = t.lines();
        assert_eq!(lines.line_count(), 2);
        assert_eq!(lines.line_str(&t, 0), "tXYwo");
        assert_eq!(lines.line_str(&t, 1), "three");
        // Trailing newline yields a trailing empty line.
        t.insert(t.len(), "\n");
        let lines = t.lines();
        assert_eq!(lines.line_count(), 3);
        assert_eq!(lines.line_str(&t, 2), "");
    }

    #[test]
    fn incremental_lines_match_rebuild() {
        let mut t = table("alpha\nbeta\ngamma");
        let mut inc = t.lines();
        let mut seed: u64 = 99;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % n.max(1)
        };
        for _ in 0..120 {
            if t.is_empty() || rnd(3) != 0 {
                let at = rnd(t.len() + 1);
                let txt = ["x", "\n", "ab\ncd", "\n\n"][rnd(4)];
                t.insert(at, txt);
                inc.apply_insert(&t, at, txt);
            } else {
                let at = rnd(t.len());
                let n = rnd(t.len() - at) + 1;
                let removed_newlines = t
                    .range_bytes(at, at + n)
                    .iter()
                    .filter(|b| **b == b'\n')
                    .count();
                t.delete(at, n);
                inc.apply_delete(&t, at, n, removed_newlines);
            }
            // Observable equivalence with a fresh rebuild (block
            // placement may legitimately differ after resyncs).
            let rebuilt = t.lines();
            assert_eq!(inc.line_count(), rebuilt.line_count(), "length {}", t.len());
            assert_eq!(inc.len, rebuilt.len);
            for i in 0..rebuilt.line_count() {
                assert_eq!(inc.byte_range(&t, i), rebuilt.byte_range(&t, i), "line {i}");
                assert_eq!(inc.line_str(&t, i), rebuilt.line_str(&t, i), "line {i}");
            }
        }
    }

    /// Edits that insert/delete thousands of lines across index
    /// blocks (and at the file edges) keep the incremental index
    /// equivalent to a rebuild and to the string model.
    #[test]
    fn incremental_lines_across_blocks() {
        let base: String = (0..5000).map(|i| format!("l{i}\n")).collect();
        let mut t = table(&base);
        let mut inc = t.lines();
        let mut model = base;
        let check = |inc: &PieceLines, t: &PieceTable, model: &str| {
            let expected: Vec<&str> = model.split('\n').collect();
            assert_eq!(inc.line_count(), expected.len());
            assert!(
                inc.blocks.len() <= expected.len() / BLOCK_LINES + 3,
                "blocks stay O(lines/{}): {}",
                BLOCK_LINES,
                inc.blocks.len()
            );
            for (i, e) in expected.iter().enumerate() {
                assert_eq!(&inc.line_str(t, i), e, "line {i}");
            }
        };
        check(&inc, &t, &model);
        // Insert 3000 lines near the top.
        let at = 100usize;
        let ins = "new\n".repeat(3000);
        t.insert(at, &ins);
        model.insert_str(at, &ins);
        inc.apply_insert(&t, at, &ins);
        check(&inc, &t, &model);
        // Delete a long span crossing many blocks.
        let (at, n) = (5000usize, 20_000usize);
        let removed_nl = model[at..at + n].matches('\n').count();
        t.delete(at, n);
        model.replace_range(at..at + n, "");
        inc.apply_delete(&t, at, n, removed_nl);
        check(&inc, &t, &model);
        // Insert at the very start, delete at the very end.
        t.insert(0, "head\n");
        model.insert_str(0, "head\n");
        inc.apply_insert(&t, 0, "head\n");
        let at = model.len() - 3;
        let removed_nl = model[at..].matches('\n').count();
        let n = model.len() - at;
        t.delete(at, n);
        model.replace_range(at.., "");
        inc.apply_delete(&t, at, n, removed_nl);
        check(&inc, &t, &model);
        // Delete everything.
        let removed_nl = model.matches('\n').count();
        let n = t.len();
        t.delete(0, n);
        model.clear();
        inc.apply_delete(&t, 0, n, removed_nl);
        check(&inc, &t, &model);
    }

    #[test]
    fn lines_match_string_model() {
        let base = "alpha\nbeta\ngamma\ndelta";
        let mut t = table(base);
        let mut model = base.to_string();
        let mut seed: u64 = 12345;
        let mut rnd = |n: usize| -> usize {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % n.max(1)
        };
        for _ in 0..80 {
            if model.is_empty() || rnd(3) != 0 {
                let at = rnd(model.len() + 1);
                let txt = ["x", "\n", "yz\n", " "][rnd(4)];
                t.insert(at, txt);
                model.insert_str(at, txt);
            } else {
                let at = rnd(model.len());
                let n = rnd(model.len() - at) + 1;
                t.delete(at, n);
                model.replace_range(at..at + n, "");
            }
            let lines = t.lines();
            let expected: Vec<&str> = model.split('\n').collect();
            assert_eq!(lines.line_count(), expected.len());
            for (i, e) in expected.iter().enumerate() {
                assert_eq!(&lines.line_str(&t, i), e, "line {i} of {:?}", model);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn edits_over_a_mapped_file() {
        let dir = std::env::temp_dir().join(format!("waypad-pt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("src.txt");
        std::fs::write(&path, "mapped content\\nsecond line\\n").unwrap();
        let map = crate::largefile::MappedFile::open(&path).unwrap();
        let mut t = PieceTable::new(Arc::new(map));
        assert_eq!(t.text(), "mapped content\\nsecond line\\n");
        t.insert(14, " EDITED");
        assert_eq!(t.text(), "mapped content EDITED\\nsecond line\\n");
        t.delete(0, 7);
        assert_eq!(t.text(), "content EDITED\\nsecond line\\n");
        // The original mapping is untouched.
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "mapped content\\nsecond line\\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
