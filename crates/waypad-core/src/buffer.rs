//! Line-based text buffer.
//!
//! The buffer stores text as a vector of lines (no `\n` inside a
//! line, always at least one line). Columns are counted in **chars**,
//! never bytes, so caret math is independent of UTF-8 encoding.
//! A text ending in a newline is represented by a trailing empty
//! line: `"a\nb\n"` is `["a", "b", ""]`.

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

#[derive(Clone, Debug, Default)]
pub struct TextBuffer {
    lines: Vec<String>,
}

impl TextBuffer {
    pub fn new() -> Self {
        Self {
            lines: vec![String::new()],
        }
    }

    pub fn from_text(text: &str) -> Self {
        let mut lines: Vec<String> = text.split('\n').map(|l| l.to_string()).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        Self { lines }
    }

    pub fn to_text(&self) -> String {
        self.lines.join("\n")
    }

    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    pub fn line(&self, line: usize) -> &str {
        self.lines.get(line).map(|s| s.as_str()).unwrap_or("")
    }

    /// Length of a line in chars.
    pub fn line_len(&self, line: usize) -> usize {
        char_len(self.line(line))
    }

    /// Total number of chars, newlines included.
    pub fn char_count(&self) -> usize {
        let text_chars: usize = self.lines.iter().map(|l| char_len(l)).sum();
        text_chars + self.lines.len().saturating_sub(1)
    }

    pub fn is_empty(&self) -> bool {
        self.lines.len() == 1 && self.lines[0].is_empty()
    }

    /// Clamp a position to the buffer (line and column).
    pub fn clamp(&self, p: Pos) -> Pos {
        let line = p.line.min(self.lines.len() - 1);
        Pos::new(line, p.col.min(self.line_len(line)))
    }

    pub fn line_start(&self, line: usize) -> Pos {
        Pos::new(line.min(self.lines.len() - 1), 0)
    }

    pub fn line_end(&self, line: usize) -> Pos {
        let line = line.min(self.lines.len() - 1);
        Pos::new(line, self.line_len(line))
    }

    pub fn doc_end(&self) -> Pos {
        self.line_end(self.lines.len() - 1)
    }

    /// Next char position (across line ends).
    pub fn next_pos(&self, p: Pos) -> Pos {
        let p = self.clamp(p);
        if p.col < self.line_len(p.line) {
            Pos::new(p.line, p.col + 1)
        } else if p.line + 1 < self.lines.len() {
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

    /// Insert `text` (may contain newlines) at `p`; returns the
    /// position just after the inserted text.
    pub fn insert(&mut self, p: Pos, text: &str) -> Pos {
        let p = self.clamp(p);
        if text.is_empty() {
            return p;
        }
        let parts: Vec<&str> = text.split('\n').collect();
        let col_byte = byte_of(&self.lines[p.line], p.col);
        let tail = self.lines[p.line].split_off(col_byte);
        let mut end;
        if parts.len() == 1 {
            let line = &mut self.lines[p.line];
            line.push_str(parts[0]);
            line.push_str(&tail);
            end = Pos::new(p.line, p.col + char_len(parts[0]));
        } else {
            let line = &mut self.lines[p.line];
            line.push_str(parts[0]);
            let last = parts[parts.len() - 1];
            let mut at = p.line + 1;
            for mid in &parts[1..parts.len() - 1] {
                self.lines.insert(at, mid.to_string());
                at += 1;
            }
            let last_line = format!("{last}{tail}");
            self.lines.insert(at, last_line);
            end = Pos::new(at, char_len(last));
        }
        // Keep `end` valid even if the buffer changed shape.
        end = self.clamp(end);
        end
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
        if a.line == b.line {
            let line = self.line(a.line);
            let lo = byte_of(line, a.col);
            let hi = byte_of(line, b.col);
            return line[lo..hi].to_string();
        }
        let mut out = String::new();
        out.push_str(&self.line(a.line)[byte_of(self.line(a.line), a.col)..]);
        out.push('\n');
        for line in a.line + 1..b.line {
            out.push_str(self.line(line));
            out.push('\n');
        }
        out.push_str(&self.line(b.line)[..byte_of(self.line(b.line), b.col)]);
        out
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
        if a.line == b.line {
            let line = &mut self.lines[a.line];
            let lo = byte_of(line, a.col);
            let hi = byte_of(line, b.col);
            line.replace_range(lo..hi, "");
        } else {
            let tail_off = byte_of(&self.lines[b.line], b.col);
            let head_off = byte_of(&self.lines[a.line], a.col);
            let tail = self.lines[b.line].split_off(tail_off);
            let _head = self.lines[a.line].split_off(head_off);
            self.lines[a.line].push_str(&tail);
            self.lines.drain(a.line + 1..=b.line);
        }
        removed
    }

    /// Char offset of `p` from the start of the buffer.
    pub fn offset(&self, p: Pos) -> usize {
        let p = self.clamp(p);
        let mut n = 0;
        for i in 0..p.line {
            n += self.line_len(i) + 1;
        }
        n + p.col
    }

    /// Inverse of [`TextBuffer::offset`].
    pub fn pos_at(&self, offset: usize) -> Pos {
        let mut left = offset;
        for (i, line) in self.lines.iter().enumerate() {
            let n = char_len(line);
            if left <= n {
                return Pos::new(i, left);
            }
            left -= n + 1; // newline
        }
        self.doc_end()
    }

    /// Is the char at `p` part of a word (alnum or underscore)?
    pub fn is_word_char_at(&self, p: Pos) -> bool {
        self.char_at(p).map(is_word_char).unwrap_or(false)
    }

    /// Start of the word (or punctuation/space run) before `p`.
    pub fn word_left(&self, p: Pos) -> Pos {
        let mut cur = self.clamp(p);
        // Skip whitespace first.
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
        // col 2 is after 'é'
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
}
