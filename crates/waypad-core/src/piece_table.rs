//! Piece table: editable text over an immutable byte source.
//!
//! The original bytes are never copied or mutated (a memory-mapped
//! large file plugs in as a [`ByteSource`]); edits append to a small
//! in-memory buffer and are represented as pieces pointing into
//! either buffer. This is the storage model that will let a
//! multi-gigabyte document be edited without loading it into RAM.

use std::sync::Arc;

/// Random-access immutable bytes (a mapped file, a vec, ...).
pub trait ByteSource: Send + Sync {
    fn len(&self) -> usize;
    fn slice(&self, start: usize, end: usize) -> &[u8];
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl ByteSource for Vec<u8> {
    fn len(&self) -> usize {
        Vec::len(self)
    }
    fn slice(&self, start: usize, end: usize) -> &[u8] {
        &self[start.min(self.len())..end.min(self.len())]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Buf {
    Original,
    Add,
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

    fn piece_bytes(&self, p: &Piece) -> &[u8] {
        match p.buf {
            Buf::Original => self.original.slice(p.start, p.start + p.len),
            Buf::Add => &self.add[p.start..p.start + p.len],
        }
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len);
        for p in &self.pieces {
            out.extend_from_slice(self.piece_bytes(p));
        }
        out
    }

    /// Write the text piece by piece (never materializing it).
    pub fn write_to(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        for p in &self.pieces {
            w.write_all(self.piece_bytes(p))?;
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
            let bytes = self.piece_bytes(p);
            let mut start = 0;
            for (i, b) in bytes.iter().enumerate() {
                if *b == b'\n' {
                    w.write_all(&bytes[start..i])?;
                    w.write_all(nl)?;
                    start = i + 1;
                }
            }
            w.write_all(&bytes[start..])?;
        }
        Ok(())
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

/// Line starts over a [`PieceTable`] snapshot: one scan of the pieces,
/// then O(1) line ranges and per-line copies (never the whole text).
#[derive(Clone, Debug)]
pub struct PieceLines {
    starts: Vec<usize>,
    len: usize,
}

impl PieceTable {
    pub fn lines(&self) -> PieceLines {
        let mut starts = vec![0usize];
        let mut off = 0usize;
        for p in &self.pieces {
            for (i, b) in self.piece_bytes(p).iter().enumerate() {
                if *b == b'\n' {
                    starts.push(off + i + 1);
                }
            }
            off += p.len;
        }
        PieceLines {
            starts,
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
            out.extend_from_slice(&self.piece_bytes(p)[s..e]);
            off = p_end;
        }
        out
    }
}

impl PieceLines {
    /// Update the index after inserting `text` at byte `at` (no full
    /// rescan: starts after `at` shift, new starts come from the
    /// inserted newlines).
    pub fn apply_insert(&mut self, at: usize, text: &str) {
        let at = at.min(self.len);
        let idx = self.starts.partition_point(|s| *s <= at);
        for s in &mut self.starts[idx..] {
            *s += text.len();
        }
        let new_starts: Vec<usize> = text.match_indices('\n').map(|(i, _)| at + i + 1).collect();
        self.starts.splice(idx..idx, new_starts);
        self.len += text.len();
    }

    /// Update the index after deleting `len` bytes at `at`.
    pub fn apply_delete(&mut self, at: usize, len: usize) {
        if len == 0 {
            return;
        }
        let at = at.min(self.len);
        let len = len.min(self.len - at);
        let end = at + len;
        let lo = self.starts.partition_point(|s| *s <= at);
        let hi = self.starts.partition_point(|s| *s <= end);
        self.starts.drain(lo..hi);
        for s in &mut self.starts[lo..] {
            *s -= len;
        }
        self.len -= len;
    }

    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    /// Index of the line containing byte offset `at`.
    pub fn line_at_byte(&self, at: usize) -> usize {
        self.starts.partition_point(|s| *s <= at).saturating_sub(1)
    }

    /// Byte range of a line including its newline (if any).
    pub fn byte_range(&self, line: usize) -> (usize, usize) {
        let s = self.starts.get(line).copied().unwrap_or(self.len);
        let e = self.starts.get(line + 1).copied().unwrap_or(self.len);
        (s.min(self.len), e.min(self.len))
    }

    /// Line text without the trailing newline.
    pub fn line(&self, table: &PieceTable, line: usize) -> Vec<u8> {
        let (s, e) = self.byte_range(line);
        let mut bytes = table.range_bytes(s, e);
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        bytes
    }

    pub fn line_str(&self, table: &PieceTable, line: usize) -> String {
        String::from_utf8_lossy(&self.line(table, line)).into_owned()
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
        assert_eq!(lines.byte_range(1), (4, 8));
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
                inc.apply_insert(at, txt);
            } else {
                let at = rnd(t.len());
                let n = rnd(t.len() - at) + 1;
                t.delete(at, n);
                inc.apply_delete(at, n);
            }
            let rebuilt = t.lines();
            assert_eq!(inc.starts, rebuilt.starts, "length {}", t.len());
            assert_eq!(inc.len, rebuilt.len);
        }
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
