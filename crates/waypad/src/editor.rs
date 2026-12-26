//! Text editor view: rendering of the buffer (gutter, text,
//! selection, caret), geometric hit testing, scrolling and the
//! editing keys. All text semantics live in `waypad_core::Document`;
//! this module only maps pixels <-> positions and keys -> operations.

use waypad_core::buffer::{byte_of, char_len};
use waypad_core::{Document, Movement, Pos};

use crate::ui::{CursorKind, FontKind, Rect, Ui};

#[derive(Clone, Debug)]
pub struct EditorStyle {
    pub font_size: f64,
    pub tab_width: usize,
    pub show_line_numbers: bool,
    pub word_wrap: bool,
    pub show_indent_guides: bool,
    pub show_whitespace: bool,
}

impl Default for EditorStyle {
    fn default() -> Self {
        Self {
            font_size: 13.0,
            tab_width: 4,
            show_line_numbers: true,
            word_wrap: false,
            show_indent_guides: true,
            show_whitespace: false,
        }
    }
}

/// Per-frame geometry derived from the font and the editor rect.
pub struct Metrics {
    pub font_size: f64,
    pub line_h: f64,
    pub text_h: f64,
    pub char_w: f64,
    pub gutter_w: f64,
    /// Gap between the gutter's right border and the first text
    /// column (0 when the gutter is hidden: its 8px width already
    /// separates border from text).
    pub text_pad: f64,
    pub text_x: f64,
    pub text_w: f64,
    pub view_h: f64,
    pub tab_width: usize,
}

pub fn metrics(ui: &Ui, doc: &Document, rect: Rect, style: &EditorStyle) -> Metrics {
    metrics_for(ui, doc.len_lines(), rect, style)
}

/// Metrics for a view that is not backed by a `Document` (mapped file).
pub fn metrics_for(ui: &Ui, line_count: usize, rect: Rect, style: &EditorStyle) -> Metrics {
    let font_size = style.font_size;
    let text_h = ui.text_height(FontKind::Mono, font_size);
    // Slightly tighter than the font box: readable but denser.
    let line_h = (text_h + 1.0).max(font_size * 1.3);
    let char_w = ui.measure("M", FontKind::Mono, font_size).max(1.0);
    let digits = line_count.max(1).to_string().len().max(3);
    let gutter_w = if style.show_line_numbers {
        digits as f64 * char_w + 16.0
    } else {
        8.0
    };
    // Keep the first glyph off the gutter border: without this it
    // starts a bare glyph-bearing away from the line, visually
    // glued to it. Clicks in the pad still map to column 0.
    let text_pad = if style.show_line_numbers { 2.0 } else { 0.0 };
    Metrics {
        font_size,
        line_h,
        text_h,
        char_w,
        gutter_w,
        text_pad,
        text_x: rect.x + gutter_w + text_pad,
        text_w: (rect.w - gutter_w - text_pad).max(10.0),
        view_h: rect.h,
        tab_width: style.tab_width,
    }
}

/// Register the I-beam cursor over the editable text columns (the
/// line-number gutter/bookmark margin keeps the default arrow).
fn register_text_cursor(ui: &mut Ui, rect: Rect, m: &Metrics) {
    let x = m.text_x;
    let w = (rect.right() - x).max(0.0);
    ui.set_cursor(Rect::new(x, rect.y, w, rect.h), CursorKind::Text);
}

/// Expand tabs to spaces using tab stops every `tab_width` columns.
pub fn expand_tabs(line: &str, tab_width: usize) -> String {
    let tab_width = tab_width.max(1);
    let mut out = String::with_capacity(line.len());
    let mut col = 0;
    for c in line.chars() {
        if c == '\t' {
            let n = tab_width - (col % tab_width);
            for _ in 0..n {
                out.push(' ');
            }
            col += n;
        } else {
            out.push(c);
            col += 1;
        }
    }
    out
}

/// Display column (after tab expansion) of a buffer char column.
pub fn display_col(line: &str, col: usize, tab_width: usize) -> usize {
    let tab_width = tab_width.max(1);
    let mut display = 0;
    for (i, c) in line.chars().enumerate() {
        if i >= col {
            break;
        }
        display += if c == '\t' {
            tab_width - (display % tab_width)
        } else {
            1
        };
    }
    display
}

/// Indent depth of a line in tab stops (leading spaces/tabs only).
pub fn indent_levels(line: &str, tab_width: usize) -> usize {
    let tw = tab_width.max(1);
    let mut d = 0usize;
    for c in line.chars() {
        match c {
            ' ' => d += 1,
            '\t' => d += tw - (d % tw),
            _ => break,
        }
    }
    d / tw
}

/// Whitespace markers of a line: `(display col, width, is_tab)` for
/// spaces and tabs, limited to the visible display range `[start, end)`.
pub fn whitespace_marks(
    line: &str,
    tab_width: usize,
    start: usize,
    end: usize,
) -> Vec<(usize, usize, bool)> {
    let tw = tab_width.max(1);
    let mut out = Vec::new();
    let mut dc = 0usize;
    for c in line.chars() {
        match c {
            '\t' => {
                let w = tw - (dc % tw);
                // A tab can straddle the row start (wrapping inside it):
                // keep the visible part.
                if dc + w > start && dc < end {
                    let s = dc.max(start);
                    let e = (dc + w).min(end);
                    out.push((s, e - s, true));
                }
                dc += w;
            }
            ' ' => {
                if dc >= start && dc < end {
                    out.push((dc, 1, false));
                }
                dc += 1;
            }
            _ => dc += 1,
        }
        if dc >= end {
            break;
        }
    }
    out
}

/// Char column nearest to a display column (inverse of `display_col`).
pub fn char_col_at(line: &str, dc: usize, tab_width: usize) -> usize {
    let tab_width = tab_width.max(1);
    let mut d = 0;
    for (i, c) in line.chars().enumerate() {
        let w = if c == '\t' {
            tab_width - (d % tab_width)
        } else {
            1
        };
        if d + w > dc {
            return if dc - d < d + w - dc { i } else { i + 1 };
        }
        d += w;
    }
    char_len(&line)
}

/// Split an expanded line into visual rows of at most `cols` columns,
/// breaking at the last space when possible. Ranges are display
/// columns `[start, end)`.
pub fn wrap_ranges(expanded: &str, cols: usize) -> Vec<(usize, usize)> {
    let len = char_len(expanded);
    let cols = cols.max(1);
    if len <= cols {
        return vec![(0, len)];
    }
    let chars: Vec<char> = expanded.chars().collect();
    let mut out = Vec::new();
    let mut start = 0;
    while start < len {
        let mut end = (start + cols).min(len);
        if end < len {
            if let Some(sp) = chars[start..end].iter().rposition(|c| *c == ' ') {
                if sp > 0 {
                    end = start + sp + 1;
                }
            }
        }
        if end <= start {
            end = (start + cols).min(len);
        }
        out.push((start, end));
        start = end;
    }
    out
}

/// Per-line visual row counts of a document at a given width.
pub struct WrapCache {
    revision: u64,
    cols: usize,
    tab_width: usize,
    /// Visual rows per logical line.
    rows: Vec<usize>,
    /// First visual row of each logical line (`rows.len() + 1` entries).
    starts: Vec<usize>,
}

impl Default for WrapCache {
    fn default() -> Self {
        Self::new()
    }
}

impl WrapCache {
    pub fn new() -> Self {
        Self {
            revision: u64::MAX,
            cols: 0,
            tab_width: 0,
            rows: Vec::new(),
            starts: vec![0],
        }
    }

    fn rows_for(doc: &Document, line: usize, cols: usize, tab_width: usize) -> usize {
        let expanded = expand_tabs(&doc.buffer.line(line), tab_width);
        wrap_ranges(&expanded, cols).len().max(1)
    }

    fn rebuild_all(&mut self, doc: &Document, cols: usize, tab_width: usize) {
        self.rows.clear();
        for line in 0..doc.len_lines() {
            self.rows.push(Self::rows_for(doc, line, cols, tab_width));
        }
        self.rebuild_starts_from(0);
    }

    /// Recompute the row-start prefix sums from `line` on (cheap
    /// arithmetic; the expensive per-line text work is not repeated).
    fn rebuild_starts_from(&mut self, line: usize) {
        self.starts.resize(self.rows.len() + 1, 0);
        let mut acc = if line == 0 { 0 } else { self.starts[line] };
        for i in line..self.rows.len() {
            acc += self.rows[i];
            self.starts[i + 1] = acc;
        }
        self.starts.truncate(self.rows.len() + 1);
    }

    /// Keep the row map in sync with the document. Edits splice only the
    /// lines the last edit touched (using `Document::last_edit`);
    /// undo/redo, width changes or a missing span fall back to a rebuild.
    pub fn ensure(&mut self, doc: &Document, cols: usize, tab_width: usize) {
        let cols = cols.max(1);
        let lines = doc.len_lines();
        if self.revision == doc.revision
            && self.cols == cols
            && self.tab_width == tab_width
            && self.rows.len() == lines
        {
            return;
        }
        let same_width = self.cols == cols && self.tab_width == tab_width;
        let mut applied = false;
        if same_width && self.revision != u64::MAX {
            // Every edit (or undo step) since the last frame, in order:
            // a multi-action command is several steps, and each one
            // splices its own line range.
            if let Some(spans) = doc.spans_since(self.revision) {
                let mut ok = !spans.is_empty();
                for span in &spans {
                    let old_end = span.line + span.old_lines;
                    let new_end = span.line + span.new_lines;
                    if old_end > self.rows.len() || new_end > lines {
                        ok = false;
                        break;
                    }
                    let fresh: Vec<usize> = (span.line..new_end)
                        .map(|l| Self::rows_for(doc, l, cols, tab_width))
                        .collect();
                    self.rows.splice(span.line..old_end, fresh);
                }
                if ok && self.rows.len() == lines {
                    // One prefix-sum rebuild for all the splices,
                    // from the earliest affected line.
                    let from = spans.iter().map(|s| s.line).min().unwrap_or(0);
                    self.rebuild_starts_from(from);
                    applied = true;
                }
            }
        }
        if !applied {
            self.rebuild_all(doc, cols, tab_width);
        }
        self.revision = doc.revision;
        self.cols = cols;
        self.tab_width = tab_width;
    }

    pub fn total_rows(&self) -> usize {
        *self.starts.last().unwrap_or(&0)
    }

    /// `(logical line, row within that line)` for a visual row.
    pub fn line_of_row(&self, row: usize) -> (usize, usize) {
        if self.starts.len() <= 1 {
            return (0, 0);
        }
        let row = row.min(self.total_rows().saturating_sub(1));
        let line = self.starts.partition_point(|s| *s <= row).saturating_sub(1);
        (line, row - self.starts[line])
    }

    /// Visual row of a caret position and the display-col start of
    /// that row.
    pub fn row_of_pos(&self, doc: &Document, pos: Pos, tab_width: usize) -> (usize, usize) {
        if self.starts.len() <= 1 {
            return (0, 0);
        }
        let line = pos.line.min(self.starts.len() - 2);
        let expanded = expand_tabs(&doc.buffer.line(line), tab_width);
        let dc = display_col(&doc.buffer.line(line), pos.col, tab_width);
        let ranges = wrap_ranges(&expanded, self.cols.max(1));
        let idx = ranges
            .iter()
            .position(|(s, e)| dc >= *s && dc < *e)
            .unwrap_or(ranges.len().saturating_sub(1));
        (
            self.starts[line] + idx,
            ranges.get(idx).map(|r| r.0).unwrap_or(0),
        )
    }

    /// Move the caret one visual row up/down, keeping the horizontal
    /// offset inside the row. `goal_in` is a column kept from a previous
    /// vertical move (a short wrapped row must not overwrite it); the
    /// returned goal is what the next move should carry.
    pub fn visual_move(
        &self,
        doc: &Document,
        caret: Pos,
        up: bool,
        tab_width: usize,
        goal_in: Option<usize>,
    ) -> (Pos, Option<usize>) {
        if self.starts.len() <= 1 {
            return (caret, goal_in);
        }
        let dc = display_col(&doc.buffer.line(caret.line), caret.col, tab_width);
        let (row, row_start) = self.row_of_pos(doc, caret, tab_width);
        let goal = goal_in.unwrap_or_else(|| dc.saturating_sub(row_start));
        let target = if up {
            row.checked_sub(1)
        } else if row + 1 < self.total_rows() {
            Some(row + 1)
        } else {
            None
        };
        let Some(target) = target else {
            return (caret, Some(goal));
        };
        let (line, row_in_line) = self.line_of_row(target);
        let text = doc.buffer.line(line);
        let expanded = expand_tabs(&text, tab_width);
        let ranges = wrap_ranges(&expanded, self.cols.max(1));
        let (s, e) = ranges.get(row_in_line).copied().unwrap_or((0, 0));
        let target_dc = (s + goal).min(e);
        (
            Pos::new(line, char_col_at(&text, target_dc, tab_width)),
            Some(goal),
        )
    }

    /// Refresh after edits using the last known view width, then move.
    /// `None` when the view has never been drawn at a known width.
    pub fn visual_move_cached(
        &mut self,
        doc: &Document,
        caret: Pos,
        up: bool,
        tab_width: usize,
        goal: Option<usize>,
    ) -> Option<(Pos, Option<usize>)> {
        if self.cols == 0 {
            return None;
        }
        self.ensure(doc, self.cols, tab_width);
        Some(self.visual_move(doc, caret, up, tab_width, goal))
    }
}

/// Width in pixels of the first `dcol` display columns of `expanded`.
/// `char_w` is the monospace advance from `Metrics`: for ASCII prefixes
/// the position is exactly `columns * advance`, which skips a
/// `text_extents` (glyph shaping) call on the hottest drawing path.
fn x_of_display(ui: &Ui, expanded: &str, dcol: usize, font_size: f64, char_w: f64) -> f64 {
    let n = dcol.min(char_len(expanded));
    let b = byte_of(expanded, n);
    let prefix = &expanded[..b];
    if prefix.is_ascii() {
        n as f64 * char_w
    } else {
        ui.measure(prefix, FontKind::Mono, font_size)
    }
}

fn bracket_open(c: char) -> Option<char> {
    match c {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        _ => None,
    }
}

fn bracket_close(c: char) -> Option<char> {
    match c {
        ')' => Some('('),
        ']' => Some('['),
        '}' => Some('{'),
        _ => None,
    }
}

/// If the caret touches a bracket, the positions of the matching pair.
/// Scans at most `CAP` characters so an unmatched bracket in a huge
/// file cannot stall a frame. The scan is line by line: looking up each
/// single char by position would materialize the line on every step
/// (quadratic in the line length).
pub fn bracket_pair(doc: &Document, caret: Pos) -> Option<(Pos, Pos)> {
    const CAP: usize = 50_000;
    let at = doc.buffer.char_at(caret);
    let prev = {
        let p = doc.buffer.prev_pos(caret);
        if p != caret {
            doc.buffer.char_at(p)
        } else {
            None
        }
    };
    let (pos, c) = match at {
        Some(c) if bracket_open(c).is_some() || bracket_close(c).is_some() => (caret, c),
        _ => match prev {
            Some(c) if bracket_open(c).is_some() || bracket_close(c).is_some() => {
                (doc.buffer.prev_pos(caret), c)
            }
            _ => return None,
        },
    };
    if let Some(close) = bracket_open(c) {
        let mut depth = 0i64;
        let mut budget = CAP;
        let mut line = pos.line;
        let mut from_col = pos.col;
        while budget > 0 && line < doc.buffer.line_count() {
            let text = doc.buffer.line(line);
            for (col, ch) in text.chars().enumerate().skip(from_col) {
                if budget == 0 {
                    break;
                }
                budget -= 1;
                if ch == c {
                    depth += 1;
                } else if ch == close {
                    depth -= 1;
                    if depth == 0 {
                        return Some((pos, Pos::new(line, col)));
                    }
                }
            }
            line += 1;
            from_col = 0;
        }
        None
    } else {
        let open = bracket_close(c)?;
        let mut depth = 0i64;
        let mut budget = CAP;
        let mut line = pos.line;
        let mut upto = pos.col + 1;
        loop {
            let text = doc.buffer.line(line);
            let slice = &text[..byte_of(&text, upto)];
            let mut col = upto.min(char_len(&text));
            for ch in slice.chars().rev() {
                col = col.saturating_sub(1);
                if budget == 0 {
                    return None;
                }
                budget -= 1;
                if ch == c {
                    depth += 1;
                } else if ch == open {
                    depth -= 1;
                    if depth == 0 {
                        return Some((Pos::new(line, col), pos));
                    }
                }
            }
            if line == 0 {
                return None;
            }
            line -= 1;
            upto = doc.buffer.line_len(line);
        }
    }
}

/// Longest *visible* line (display columns) from the last draw.
/// The horizontal scrollbar is a viewport measurement: it never scans
/// the whole file, so its cost is independent of document size.
#[derive(Default)]
pub struct WidthCache {
    max_display: usize,
}

impl WidthCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn visible_max(&self) -> usize {
        self.max_display
    }

    pub fn set_visible_max(&mut self, max: usize) {
        self.max_display = max;
    }
}

/// Columns of text that fit in the editor's text area.
pub fn text_cols(ui: &Ui, doc: &Document, rect: Rect, style: &EditorStyle) -> usize {
    let m = metrics(ui, doc, rect, style);
    // Reserve the overlaid vertical scrollbar's width: wrapped text
    // must not run underneath it.
    ((m.text_w - 10.0).max(m.char_w) / m.char_w).floor() as usize
}

/// Content height in pixels (visual rows when wrapping).
pub fn content_height(
    ui: &Ui,
    doc: &Document,
    rect: Rect,
    style: &EditorStyle,
    wrap: &mut WrapCache,
) -> f64 {
    let m = metrics(ui, doc, rect, style);
    if style.word_wrap {
        let cols = text_cols(ui, doc, rect, style);
        wrap.ensure(doc, cols, style.tab_width);
        wrap.total_rows() as f64 * m.line_h
    } else {
        doc.len_lines() as f64 * m.line_h
    }
}

pub fn clamp_scroll(
    ui: &Ui,
    doc: &Document,
    rect: Rect,
    scroll: &mut f64,
    style: &EditorStyle,
    wrap: &mut WrapCache,
) {
    let max = (content_height(ui, doc, rect, style, wrap) - rect.h).max(0.0);
    *scroll = scroll.clamp(0.0, max);
}

/// Scroll just enough that the caret is visible.
pub fn ensure_visible(
    ui: &Ui,
    doc: &Document,
    rect: Rect,
    scroll: &mut f64,
    scroll_x: &mut f64,
    style: &EditorStyle,
    wrap: &mut WrapCache,
) {
    let m = metrics(ui, doc, rect, style);
    // Every caret participates: adding a cursor off-screen (Ctrl+D,
    // Ctrl+Alt+Down, Ctrl+click) must reveal it, not just the primary.
    let rows: Vec<usize> = if style.word_wrap {
        let cols = text_cols(ui, doc, rect, style);
        wrap.ensure(doc, cols, style.tab_width);
        doc.all_carets()
            .iter()
            .map(|p| wrap.row_of_pos(doc, *p, style.tab_width).0)
            .collect()
    } else {
        doc.all_carets().iter().map(|p| p.line).collect()
    };
    let row_lo = rows.iter().copied().min().unwrap_or(0);
    let row_hi = rows.iter().copied().max().unwrap_or(0);
    if (row_hi - row_lo + 1) as f64 * m.line_h <= m.view_h {
        // The whole cursor set fits: scroll to its bounding box.
        let y0 = row_lo as f64 * m.line_h;
        let y1 = (row_hi + 1) as f64 * m.line_h;
        if y0 < *scroll {
            *scroll = y0;
        }
        if y1 > *scroll + m.view_h {
            *scroll = y1 - m.view_h;
        }
    } else {
        // Spread wider than the view: follow the primary caret.
        let row = if style.word_wrap {
            wrap.row_of_pos(doc, doc.caret, style.tab_width).0
        } else {
            doc.caret.line
        };
        let y0 = row as f64 * m.line_h;
        let y1 = y0 + m.line_h;
        if y0 < *scroll {
            *scroll = y0;
        }
        if y1 > *scroll + m.view_h {
            *scroll = y1 - m.view_h;
        }
    }
    clamp_scroll(ui, doc, rect, scroll, style, wrap);
    if style.word_wrap {
        *scroll_x = 0.0;
        return;
    }
    // Every caret participates horizontally too: the leftmost one must
    // not sit left of the view nor the rightmost one past it.
    let xs: Vec<f64> = doc
        .all_carets()
        .iter()
        .map(|p| {
            let line = doc.buffer.line(p.line);
            let expanded = expand_tabs(&line, style.tab_width);
            let dc = display_col(&line, p.col, style.tab_width);
            x_of_display(ui, &expanded, dc, style.font_size, m.char_w)
        })
        .collect();
    if let (Some(lo), Some(hi)) = (
        xs.iter().copied().reduce(f64::min),
        xs.iter().copied().reduce(f64::max),
    ) {
        if lo < *scroll_x {
            *scroll_x = lo;
        }
        if hi > *scroll_x + m.text_w - 12.0 {
            *scroll_x = hi - m.text_w + 12.0;
        }
    }
    *scroll_x = scroll_x.max(0.0);
}

/// Which buffer position a point in the editor rect refers to.
#[allow(clippy::too_many_arguments)]
pub fn pos_at_point(
    ui: &Ui,
    doc: &Document,
    rect: Rect,
    scroll: f64,
    scroll_x: f64,
    style: &EditorStyle,
    wrap: &mut WrapCache,
    x: f64,
    y: f64,
) -> Pos {
    let m = metrics(ui, doc, rect, style);
    let row = (((y - rect.y) + scroll) / m.line_h).floor().max(0.0) as usize;
    let (line, row_range) = if style.word_wrap {
        let cols = text_cols(ui, doc, rect, style);
        wrap.ensure(doc, cols, style.tab_width);
        let (l, row_in) = wrap.line_of_row(row);
        let expanded = expand_tabs(&doc.buffer.line(l), style.tab_width);
        let ranges = wrap_ranges(&expanded, cols);
        (l, ranges.get(row_in).copied())
    } else {
        (row.min(doc.len_lines().saturating_sub(1)), None)
    };
    let line_str = doc.buffer.line(line);
    let expanded = expand_tabs(&line_str, style.tab_width);
    let mut target = (x - m.text_x + scroll_x).max(0.0);
    // A wrapped row starts at its first column, so the click offset is
    // relative to that column, not to the line start.
    if let Some((s, _)) = row_range {
        target += x_of_display(ui, &expanded, s, style.font_size, m.char_w);
    }
    // Monotonic x per column: binary search the nearest char boundary.
    let total = char_len(&line_str);
    let mut lo = 0usize;
    let mut hi = total;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let dc = display_col(&line_str, mid, style.tab_width);
        if x_of_display(ui, &expanded, dc, style.font_size, m.char_w) < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let cand = lo;
    let prev = cand.saturating_sub(1);
    let xc = |c: usize| {
        let dc = display_col(&line_str, c, style.tab_width);
        x_of_display(ui, &expanded, dc, style.font_size, m.char_w)
    };
    let col = if (xc(cand) - target).abs() <= (xc(prev) - target).abs() {
        cand
    } else {
        prev
    };
    match row_range {
        Some((s, e)) => {
            let dc = display_col(&line_str, col, style.tab_width).clamp(s, e);
            Pos::new(line, char_col_at(&line_str, dc, style.tab_width))
        }
        None => Pos::new(line, col),
    }
}

/// Vertical scrollbar geometry for an editor view: `(track, thumb)`.
#[derive(Clone, Copy, Debug)]
pub struct SbGeom {
    pub track: Rect,
    pub thumb: Rect,
}

/// Thumb rect inside `track` for a view of `view` px over `content`
/// px at `scroll`. `None` when everything fits.
pub fn thumb_rect(track: Rect, view: f64, content: f64, scroll: f64) -> Option<Rect> {
    if content <= view + 0.5 {
        return None;
    }
    let max = content - view;
    // A 24px minimum grab, but never more than the track itself (a
    // tiny view makes the track shorter than the minimum).
    let thumb_h = (track.h * view / content).clamp(track.h.min(24.0), track.h);
    let t = (scroll / max).clamp(0.0, 1.0);
    let y = track.y + (track.h - thumb_h) * t;
    Some(Rect::new(track.x + 2.0, y, 6.0, thumb_h))
}

pub fn max_scroll(
    ui: &Ui,
    doc: &Document,
    rect: Rect,
    style: &EditorStyle,
    wrap: &mut WrapCache,
) -> f64 {
    (content_height(ui, doc, rect, style, wrap) - rect.h).max(0.0)
}

pub fn vscrollbar(
    ui: &Ui,
    doc: &Document,
    rect: Rect,
    scroll: f64,
    style: &EditorStyle,
    wrap: &mut WrapCache,
) -> Option<SbGeom> {
    let content = content_height(ui, doc, rect, style, wrap);
    let track = Rect::new(
        rect.right() - 10.0,
        rect.y + 2.0,
        10.0,
        (rect.h - 4.0).max(1.0),
    );
    let thumb = thumb_rect(track, rect.h, content, scroll)?;
    Some(SbGeom { track, thumb })
}

pub fn max_scroll_x(
    ui: &Ui,
    doc: &Document,
    rect: Rect,
    style: &EditorStyle,
    width: &mut WidthCache,
) -> f64 {
    let m = metrics(ui, doc, rect, style);
    let content = width.visible_max() as f64 * m.char_w + m.char_w * 2.0;
    (content - m.text_w).max(0.0)
}

/// Horizontal thumb for a view of `view` px over `view + max` px of
/// content at `scroll_x`. `None` when everything fits.
pub fn hthumb_rect(track: Rect, view: f64, max_scroll: f64, scroll_x: f64) -> Option<Rect> {
    if max_scroll <= 0.5 {
        return None;
    }
    let content = view + max_scroll;
    let thumb_w = (track.w * view / content).clamp(track.w.min(24.0), track.w);
    let t = (scroll_x / max_scroll).clamp(0.0, 1.0);
    let x = track.x + (track.w - thumb_w) * t;
    Some(Rect::new(x, track.y + 2.0, thumb_w, 6.0))
}

/// Horizontal scrollbar geometry: `(track, thumb)`.
pub fn hscrollbar(
    ui: &Ui,
    doc: &Document,
    rect: Rect,
    scroll_x: f64,
    style: &EditorStyle,
    width: &mut WidthCache,
) -> Option<(Rect, Rect)> {
    let m = metrics(ui, doc, rect, style);
    let max = max_scroll_x(ui, doc, rect, style, width);
    let track = Rect::new(
        m.text_x,
        rect.bottom() - 10.0,
        (m.text_w - 10.0).max(1.0),
        10.0,
    );
    let thumb = hthumb_rect(track, m.text_w, max, scroll_x)?;
    Some((track, thumb))
}

fn rgba(c: crate::ui::Rgb, a: f64) -> (f64, f64, f64, f64) {
    (c.0, c.1, c.2, a)
}

/// Severity colour for a diagnostic squiggle.
fn diag_color(sev: waypad_core::lsp::Severity) -> (f64, f64, f64) {
    use waypad_core::lsp::Severity;
    match sev {
        Severity::Error => (0.85, 0.15, 0.15),
        Severity::Warning => (0.9, 0.55, 0.1),
        Severity::Information => (0.2, 0.45, 0.9),
        Severity::Hint => (0.55, 0.55, 0.55),
    }
}

/// Draw one editor view. `active` controls caret/current-line chrome;
/// `matches` are find-bar hits to tint (only for the active tab);
/// `syntax` enables per-line highlighting when the language is known;
/// `diags` are language-server diagnostics to underline.
#[allow(clippy::too_many_arguments)]
pub fn draw(
    ui: &mut Ui,
    doc: &Document,
    matches: &[(Pos, Pos)],
    rect: Rect,
    scroll: f64,
    scroll_x: f64,
    style: &EditorStyle,
    active: bool,
    blink: bool,
    syntax: Option<(crate::syntax::Lang, &mut crate::syntax::LexCache)>,
    wrap: &mut WrapCache,
    width: &mut WidthCache,
    large: bool,
    bookmarks: &std::collections::BTreeSet<usize>,
    diags: &[waypad_core::lsp::Diagnostic],
) {
    use crate::ui::Rgb;
    let m = metrics(ui, doc, rect, style);
    register_text_cursor(ui, rect, &m);
    let pal = ui.st.palette;
    let bg: Rgb = pal.field_bg;
    ui.fill(rect, bg);
    // Gutter.
    let gutter = Rect::new(rect.x, rect.y, m.gutter_w, rect.h);
    ui.fill(gutter, pal.window);
    ui.fill(
        Rect::new(m.text_x - m.text_pad - 1.0, rect.y, 1.0, rect.h),
        pal.border,
    );

    let cols = text_cols(ui, doc, rect, style);
    if style.word_wrap {
        wrap.ensure(doc, cols, m.tab_width);
    }
    let content_h = if style.word_wrap {
        wrap.total_rows() as f64 * m.line_h
    } else {
        doc.len_lines() as f64 * m.line_h
    };
    let scroll = scroll.clamp(0.0, (content_h - rect.h).max(0.0));
    let scroll_x = if style.word_wrap { 0.0 } else { scroll_x };
    let all_sel = doc.all_selections();
    let caret_lines: Vec<usize> = doc.all_carets().iter().map(|p| p.line).collect();
    let dark = pal.field_bg.0 + pal.field_bg.1 + pal.field_bg.2 < 1.5;
    let brackets = if active && !large {
        bracket_pair(doc, doc.caret)
    } else {
        None
    };
    let (syn_lang, mut syn_cache) = match syntax {
        Some((l, c)) => (l, Some(c)),
        None => (crate::syntax::Lang::Plain, None),
    };

    // Visual rows to paint: (logical line, display start/end, y, first
    // row of the line?). Without wrapping every logical line is one row.
    let mut rows: Vec<(usize, usize, usize, f64, bool)> = Vec::new();
    if style.word_wrap {
        let first_row = (scroll / m.line_h).floor().max(0.0) as usize;
        let count = (rect.h / m.line_h).ceil() as usize + 2;
        let total = wrap.total_rows();
        for r in first_row..(first_row + count).min(total.max(1)) {
            let (line, row_in) = wrap.line_of_row(r);
            let expanded = expand_tabs(&doc.buffer.line(line), m.tab_width);
            let ranges = wrap_ranges(&expanded, cols);
            let (s, e) = ranges.get(row_in).copied().unwrap_or((0, 0));
            rows.push((
                line,
                s,
                e,
                rect.y + r as f64 * m.line_h - scroll,
                row_in == 0,
            ));
        }
    } else {
        let first = (scroll / m.line_h).floor().max(0.0) as usize;
        let count = (rect.h / m.line_h).ceil() as usize + 1;
        let last = (first + count).min(doc.len_lines());
        for line in first..last {
            let expanded = expand_tabs(&doc.buffer.line(line), m.tab_width);
            rows.push((
                line,
                0,
                char_len(&expanded),
                rect.y + line as f64 * m.line_h - scroll,
                true,
            ));
        }
    }

    ui.ctx.save();
    // Clip to the text area only: the gutter (line numbers, bookmark
    // dots) is drawn after this clip is restored, so a horizontally
    // scrolled line can never paint over it.
    ui.ctx.rectangle(m.text_x, rect.y, m.text_w, rect.h);
    let _ = ui.ctx.clip();
    let mut visible_max = 0usize;
    let mut gutter_rows: Vec<(usize, f64, bool)> = Vec::new();
    for (line_i, start, end, y, show_number) in rows {
        visible_max = visible_max.max(end);
        gutter_rows.push((line_i, y, show_number));
        let line = doc.buffer.line(line_i);
        let expanded = expand_tabs(&line, m.tab_width);
        // x is relative to the row's first column: a wrapped
        // continuation row starts at the left margin, not at the
        // absolute column x (which would push it off the right edge).
        let row_x0 = x_of_display(ui, &expanded, start, m.font_size, m.char_w);
        let x_at = |ui: &Ui, dc: usize| {
            m.text_x - scroll_x + x_of_display(ui, &expanded, dc, m.font_size, m.char_w) - row_x0
        };
        if active && caret_lines.contains(&line_i) {
            ui.fill_rgba(
                Rect::new(m.text_x - m.text_pad, y, m.text_w + m.text_pad, m.line_h),
                rgba(pal.accent, 0.06),
            );
        }
        let wash = |ui: &mut Ui, ms: usize, me: usize, color: (f64, f64, f64, f64)| {
            let s = ms.max(start);
            let e = me.min(end);
            if e > s {
                let x0 = x_at(ui, s);
                let x1 = x_at(ui, e);
                ui.fill_rgba(
                    Rect::new(
                        x0.max(m.text_x),
                        y,
                        (x1 - x0.max(m.text_x)).max(0.0),
                        m.line_h,
                    ),
                    color,
                );
            }
        };
        // Find-bar hits (amber wash under the selection).
        for (mlo, mhi) in matches {
            if line_i < mlo.line || line_i > mhi.line {
                continue;
            }
            let ms = if line_i == mlo.line {
                display_col(&line, mlo.col, m.tab_width)
            } else {
                0
            };
            let me = if line_i == mhi.line {
                display_col(&line, mhi.col, m.tab_width)
            } else {
                char_len(&expanded)
            };
            wash(ui, ms, me, (0.95, 0.7, 0.1, 0.28));
        }
        for (lo, hi) in &all_sel {
            let (lo, hi) = (*lo, *hi);
            if line_i >= lo.line && line_i <= hi.line {
                let ss = if line_i == lo.line {
                    display_col(&line, lo.col, m.tab_width)
                } else {
                    0
                };
                let se = if line_i == hi.line {
                    display_col(&line, hi.col, m.tab_width)
                } else {
                    char_len(&expanded)
                };
                wash(ui, ss, se, rgba(pal.sel_bg, 0.30));
            }
        }
        if let Some((ba, bb)) = brackets {
            for bp in [ba, bb] {
                if bp.line == line_i {
                    let dc = display_col(&line, bp.col, m.tab_width);
                    if dc >= start && dc < end {
                        let x0 = x_at(ui, dc);
                        let x1 = x_at(ui, dc + 1);
                        ui.fill_rgba(
                            Rect::new(x0, y + 1.0, (x1 - x0).max(2.0), m.line_h - 2.0),
                            rgba(pal.accent, 0.30),
                        );
                    }
                }
            }
        }
        if style.show_indent_guides {
            let levels = indent_levels(&line, m.tab_width);
            for lv in 1..=levels {
                let dc = lv * m.tab_width;
                if dc >= start && dc < end {
                    let gx = x_at(ui, dc);
                    ui.fill_rgba(Rect::new(gx, y, 1.0, m.line_h), rgba(pal.text_dim, 0.22));
                }
            }
        }
        let text_y = y + (m.line_h - m.text_h) / 2.0;
        if let Some(cache) = syn_cache.as_mut() {
            cache.prepare_doc(syn_lang, doc);
            cache.ensure_upto(&doc.buffer, line_i);
            let mut st = cache.start_state(line_i);
            for (s, e, kind) in crate::syntax::lex_line(syn_lang, &line, &mut st) {
                let ds = display_col(&line, s, m.tab_width).max(start);
                let de = display_col(&line, e.min(char_len(&line)), m.tab_width).min(end);
                if ds >= de {
                    continue;
                }
                let seg = &expanded[byte_of(&expanded, ds)..byte_of(&expanded, de)];
                ui.text(
                    x_at(ui, ds),
                    text_y,
                    seg,
                    FontKind::Mono,
                    m.font_size,
                    crate::syntax::color(kind, dark),
                );
            }
        } else if end > start {
            ui.text(
                x_at(ui, start),
                text_y,
                &expanded[byte_of(&expanded, start)..byte_of(&expanded, end)],
                FontKind::Mono,
                m.font_size,
                pal.text,
            );
        }
        // Diagnostics: a squiggle under the offending span (clipped
        // to this visual row, like the find washes above).
        for d in diags {
            if line_i < d.start.line || line_i > d.end.line {
                continue;
            }
            let ds = if line_i == d.start.line {
                display_col(&line, d.start.col, m.tab_width)
            } else {
                0
            };
            let de = if line_i == d.end.line {
                display_col(&line, d.end.col, m.tab_width)
            } else {
                char_len(&expanded)
            };
            let (s, e) = (ds.max(start), de.min(end));
            if e <= s {
                continue;
            }
            let (x0, x1) = (x_at(ui, s), x_at(ui, e));
            if x1 <= x0 {
                continue;
            }
            let (r, g, b) = diag_color(d.severity);
            ui.ctx.set_source_rgba(r, g, b, 0.9);
            ui.ctx.set_line_width(1.0);
            let yb = y + m.line_h - 2.0;
            ui.ctx.move_to(x0, yb);
            let steps = ((x1 - x0) / 3.0).ceil().max(1.0) as usize;
            for i in 1..=steps {
                let x = (x0 + i as f64 * 3.0).min(x1);
                ui.ctx.line_to(x, if i % 2 == 0 { yb - 1.5 } else { yb });
            }
            let _ = ui.ctx.stroke();
        }
        if style.show_whitespace && !large {
            for (dc, wd, is_tab) in whitespace_marks(&line, m.tab_width, start, end) {
                let x = x_at(ui, dc);
                if is_tab {
                    let x2 = x_at(ui, dc + wd);
                    ui.ctx
                        .set_source_rgba(pal.text_dim.0, pal.text_dim.1, pal.text_dim.2, 0.45);
                    ui.ctx.set_line_width(1.0);
                    ui.ctx.move_to(x + 2.0, y + m.line_h / 2.0);
                    ui.ctx.line_to(x2 - 2.0, y + m.line_h / 2.0);
                    ui.ctx.move_to(x2 - 5.0, y + m.line_h / 2.0 - 2.5);
                    ui.ctx.line_to(x2 - 2.0, y + m.line_h / 2.0);
                    ui.ctx.line_to(x2 - 5.0, y + m.line_h / 2.0 + 2.5);
                    let _ = ui.ctx.stroke();
                } else {
                    ui.ctx
                        .set_source_rgba(pal.text_dim.0, pal.text_dim.1, pal.text_dim.2, 0.5);
                    ui.ctx.arc(
                        x + m.char_w / 2.0,
                        y + m.line_h / 2.0,
                        1.0,
                        0.0,
                        std::f64::consts::TAU,
                    );
                    let _ = ui.ctx.fill();
                }
            }
        }
    }
    // Carets (primary first, then the multi-cursor ones).
    if active {
        for cp in doc.all_carets() {
            let line = doc.buffer.line(cp.line);
            let expanded = expand_tabs(&line, m.tab_width);
            let dc = display_col(&line, cp.col, m.tab_width);
            let (row, row_start) = if style.word_wrap {
                wrap.row_of_pos(doc, cp, m.tab_width)
            } else {
                (cp.line, 0)
            };
            let x = m.text_x - scroll_x + x_of_display(ui, &expanded, dc, m.font_size, m.char_w)
                - x_of_display(ui, &expanded, row_start, m.font_size, m.char_w);
            let y = rect.y + row as f64 * m.line_h - scroll;
            // Recorded even while the caret is hidden: the blink
            // band (snapshot + caret overlay) is built from these.
            // Only when the caret is actually visible inside the text
            // area, though: the overlay repaints these unclipped on top
            // of the finished frame, so a scrolled-off caret (e.g. a
            // secondary multi-cursor far above the view, or one scrolled
            // left under the gutter) would otherwise be painted over the
            // gutter/menubar.
            if y >= rect.y && y < rect.y + rect.h && x >= m.text_x && x < rect.x + rect.w {
                ui.st.caret_rects.push(Rect::new(x, y, 1.0, m.line_h));
            }
            if blink {
                // One pixel, exactly at the insertion point: the mono
                // font has almost no side bearing, so a wider bar would
                // overlap the next glyph's stem.
                ui.fill(Rect::new(x, y + 1.0, 1.0, m.line_h - 2.0), pal.text);
            }
        }
    }
    let _ = ui.ctx.restore();
    // Gutter marks and numbers, after the text clip is gone: a
    // horizontally scrolled line can no longer paint over them.
    for (line_i, y, show_number) in gutter_rows {
        if show_number && bookmarks.contains(&line_i) {
            ui.ctx
                .set_source_rgb(pal.accent.0, pal.accent.1, pal.accent.2);
            ui.ctx.arc(
                rect.x + 6.0,
                y + m.line_h / 2.0,
                3.0,
                0.0,
                std::f64::consts::TAU,
            );
            let _ = ui.ctx.fill();
        }
        if style.show_line_numbers && show_number {
            let num = (line_i + 1).to_string();
            let nw = ui.measure(&num, FontKind::Sans, 12.0);
            ui.text(
                m.text_x - m.text_pad - 8.0 - nw,
                y + (m.line_h - 15.0) / 2.0,
                &num,
                FontKind::Sans,
                12.0,
                if active && caret_lines.contains(&line_i) {
                    pal.text
                } else {
                    pal.text_dim
                },
            );
        }
    }
    width.set_visible_max(visible_max);
    // Overlay scrollbar (drawn above the text clip).
    let content = if style.word_wrap {
        wrap.total_rows() as f64 * m.line_h
    } else {
        doc.len_lines() as f64 * m.line_h
    };
    let track = Rect::new(
        rect.right() - 10.0,
        rect.y + 2.0,
        10.0,
        (rect.h - 4.0).max(1.0),
    );
    if let Some(thumb) = thumb_rect(track, rect.h, content, scroll) {
        let hovered = ui.hovered(track);
        if hovered {
            ui.fill_rrect_rgba(track, 3.0, rgba(pal.border, 0.18));
        }
        ui.fill_rrect_rgba(
            thumb,
            3.0,
            rgba(pal.border_strong, if hovered { 0.95 } else { 0.55 }),
        );
    }
    ui.set_cursor(track, CursorKind::Default);
    // No horizontal scrollbar while wrapping: the wrapped view never
    // scrolls sideways, so the bar would be inert (and steal presses
    // over the text's bottom rows).
    let hsb = if style.word_wrap {
        None
    } else {
        hscrollbar(ui, doc, rect, scroll_x, style, width)
    };
    if let Some((track, thumb)) = hsb {
        ui.set_cursor(track, CursorKind::Default);
        let hovered = ui.hovered(track);
        if hovered {
            ui.fill_rrect_rgba(track, 3.0, rgba(pal.border, 0.18));
        }
        ui.fill_rrect_rgba(
            thumb,
            3.0,
            rgba(pal.border_strong, if hovered { 0.95 } else { 0.55 }),
        );
    }
}

/// Read-only rendering of a mapped file window: gutter, text and
/// scrollbar, decoding only the visible lines.
pub fn draw_mapped(
    ui: &mut Ui,
    view: &waypad_core::LineView,
    rect: Rect,
    scroll: f64,
    style: &EditorStyle,
) {
    let m = metrics_for(ui, view.line_count(), rect, style);
    register_text_cursor(ui, rect, &m);
    let pal = ui.st.palette;
    ui.fill(rect, pal.field_bg);
    ui.fill(Rect::new(rect.x, rect.y, m.gutter_w, rect.h), pal.window);
    ui.fill(
        Rect::new(m.text_x - m.text_pad - 1.0, rect.y, 1.0, rect.h),
        pal.border,
    );
    let content_h = view.line_count() as f64 * m.line_h;
    let scroll = scroll.clamp(0.0, (content_h - rect.h).max(0.0));
    let first = (scroll / m.line_h).floor().max(0.0) as usize;
    let count = (rect.h / m.line_h).ceil() as usize + 1;
    let _ = ui.ctx.save();
    // Clip from the editor's left edge, not the text area, so the
    // gutter line numbers (drawn left of text_x) are not clipped
    // away — same fix as in `draw` above.
    ui.ctx
        .rectangle(rect.x, rect.y, m.text_x - rect.x + m.text_w, rect.h);
    let _ = ui.ctx.clip();
    for line_i in first..(first + count).min(view.line_count()) {
        let y = rect.y + line_i as f64 * m.line_h - scroll;
        // Raw mapped bytes still hold CRs of mixed-ending files and
        // other control bytes: never draw them as glyphs.
        let raw = String::from_utf8_lossy(view.file.line(line_i));
        let clean: String = raw
            .trim_end_matches('\r')
            .chars()
            .map(|c| {
                if c.is_control() && c != '\t' {
                    '\u{FFFD}'
                } else {
                    c
                }
            })
            .collect();
        let text = expand_tabs(&clean, m.tab_width);
        ui.text(
            m.text_x,
            y + (m.line_h - m.text_h) / 2.0,
            &text,
            FontKind::Mono,
            m.font_size,
            pal.text,
        );
        if style.show_line_numbers {
            let num = (line_i + 1).to_string();
            let nw = ui.measure(&num, FontKind::Sans, 12.0);
            ui.text(
                m.text_x - m.text_pad - 8.0 - nw,
                y + (m.line_h - 15.0) / 2.0,
                &num,
                FontKind::Sans,
                12.0,
                pal.text_dim,
            );
        }
    }
    let _ = ui.ctx.restore();
    let track = Rect::new(
        rect.right() - 10.0,
        rect.y + 2.0,
        10.0,
        (rect.h - 4.0).max(1.0),
    );
    if let Some(thumb) = thumb_rect(track, rect.h, content_h, scroll) {
        ui.fill_rrect_rgba(thumb, 3.0, rgba(pal.border_strong, 0.55));
    }
}

/// Effect of an editing key the app must perform (needs Wayland or
/// file dialogs): everything else is handled inside this module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditEffect {
    Handled,
    NotHandled,
    Copy,
    Cut,
    Paste,
    Save,
    SaveAs,
    Find,
    Replace,
    Goto,
}

/// Select the text between the bracket pair at the caret.
/// Returns true when a non-empty range was selected.
pub fn select_between_brackets(doc: &mut Document) -> bool {
    let caret = doc.caret;
    let Some((open, close)) = bracket_pair(doc, caret) else {
        return false;
    };
    let lo = doc.buffer.next_pos(open);
    if lo >= close {
        return false;
    }
    // set_caret also breaks the undo merge group.
    doc.set_caret(lo, false);
    doc.set_caret(close, true);
    true
}

/// Bracket/quote pairing: an opener wraps the selection or inserts
/// its closer with the caret between; typing a closer that is already
/// next to the caret just steps over it. Returns true when handled.
fn auto_pair(doc: &mut Document, c: char) -> bool {
    let has_selection = doc.selection_range().is_some();
    // A closer already next to the caret is the one we inserted:
    // step over it instead of inserting another (only without a
    // selection, which should be wrapped instead).
    if !has_selection
        && matches!(c, ')' | ']' | '}' | '"' | '\'')
        && doc.buffer.char_at(doc.caret) == Some(c)
    {
        doc.move_caret(Movement::Right, false, 20);
        return true;
    }
    let closer = match c {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '"' => Some('"'),
        '\'' => Some('\''),
        _ => None,
    };
    if let Some(close) = closer {
        if let Some((lo, hi)) = doc.selection_range() {
            let sel = doc.buffer.slice(lo, hi);
            let head = format!("{c}{sel}");
            let anchor = Pos::new(lo.line, lo.col + 1);
            let caret = waypad_core::document::advance(lo, &head);
            doc.replace_range(lo, hi, &format!("{head}{close}"));
            doc.anchor = Some(anchor);
            doc.caret = caret;
        } else {
            // A quote right after a word is literal text (the
            // apostrophe in "don't"), not the start of a pair:
            // closing it would give "don''t".
            let after_word = (doc.caret.col > 0 || doc.caret.line > 0)
                && doc
                    .buffer
                    .char_at(doc.buffer.prev_pos(doc.caret))
                    .is_some_and(|p| p.is_alphanumeric());
            if (c == '\'' || c == '"') && after_word {
                return false;
            }
            doc.insert(&format!("{c}{close}"));
            doc.move_caret(Movement::Left, false, 20);
        }
        return true;
    }
    false
}

/// Editing keys for the focused document.
#[allow(clippy::too_many_arguments)]
pub fn handle_key(
    doc: &mut Document,
    sym: u32,
    ctrl: bool,
    shift: bool,
    alt: bool,
    utf8: &str,
    tab_width: usize,
) -> EditEffect {
    use xkbcommon::xkb::keysyms::*;
    let page = 20;
    if alt {
        return EditEffect::NotHandled;
    }
    if doc.readonly {
        // A large-file preview: navigation, selection, copy and the
        // find bar stay usable; anything that would modify the buffer
        // is swallowed.
        let allowed = matches!(sym, _ if sym == KEY_Left
            || sym == KEY_Right
            || sym == KEY_Up
            || sym == KEY_Down
            || sym == KEY_Home
            || sym == KEY_End
            || sym == KEY_Page_Up
            || sym == KEY_Page_Down
            || sym == KEY_Escape)
            || (ctrl && (sym == KEY_a || sym == KEY_c || sym == KEY_f || sym == KEY_g));
        if !allowed {
            return EditEffect::Handled;
        }
    }
    if ctrl {
        match sym {
            s if s == KEY_z => {
                if shift {
                    doc.redo();
                } else {
                    doc.undo();
                }
                EditEffect::Handled
            }
            s if s == KEY_y => {
                doc.redo();
                EditEffect::Handled
            }
            s if s == KEY_d => {
                if shift {
                    doc.duplicate_line();
                } else {
                    doc.add_next_occurrence();
                }
                EditEffect::Handled
            }
            s if s == KEY_l => {
                doc.delete_lines();
                EditEffect::Handled
            }
            s if s == KEY_j => {
                doc.join_lines();
                EditEffect::Handled
            }
            s if s == KEY_Up && shift => {
                doc.move_line(true);
                EditEffect::Handled
            }
            s if s == KEY_Down && shift => {
                doc.move_line(false);
                EditEffect::Handled
            }
            s if s == KEY_a => {
                doc.select_all();
                EditEffect::Handled
            }
            s if s == KEY_u => {
                doc.soft_undo_cursor();
                EditEffect::Handled
            }
            s if s == KEY_c => EditEffect::Copy,
            s if s == KEY_x => EditEffect::Cut,
            s if s == KEY_v => EditEffect::Paste,
            s if s == KEY_s => {
                if shift {
                    EditEffect::SaveAs
                } else {
                    EditEffect::Save
                }
            }
            s if s == KEY_f => EditEffect::Find,
            s if s == KEY_h => EditEffect::Replace,
            s if s == KEY_g => EditEffect::Goto,
            s if s == KEY_Left => {
                doc.move_caret(Movement::WordLeft, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_Right => {
                doc.move_caret(Movement::WordRight, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_Home => {
                doc.move_caret(Movement::DocStart, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_End => {
                doc.move_caret(Movement::DocEnd, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_BackSpace => {
                doc.delete_word_back();
                EditEffect::Handled
            }
            s if s == KEY_Delete => {
                doc.delete_word_forward();
                EditEffect::Handled
            }
            _ => EditEffect::NotHandled,
        }
    } else {
        match sym {
            s if s == KEY_Return || s == KEY_KP_Enter => {
                doc.newline();
                EditEffect::Handled
            }
            s if s == KEY_BackSpace => {
                doc.backspace();
                EditEffect::Handled
            }
            s if s == KEY_Delete => {
                doc.delete_forward();
                EditEffect::Handled
            }
            s if s == KEY_Left => {
                doc.move_caret(Movement::Left, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_Right => {
                doc.move_caret(Movement::Right, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_Up => {
                doc.move_caret(Movement::Up, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_Down => {
                doc.move_caret(Movement::Down, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_Home => {
                doc.move_caret(Movement::Home, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_End => {
                doc.move_caret(Movement::End, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_Page_Up => {
                doc.move_caret(Movement::PageUp, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_Page_Down => {
                doc.move_caret(Movement::PageDown, shift, page);
                EditEffect::Handled
            }
            s if s == KEY_Tab => {
                let tw = tab_width.max(1);
                if shift || doc.selection_range().is_some() {
                    // Tab on a selection indents its lines; Shift+Tab
                    // unindents them (or the caret line).
                    if shift {
                        doc.unindent_lines(tw);
                    } else {
                        doc.indent_lines(tw);
                    }
                } else {
                    // Pad to the next tab stop in *display* columns:
                    // tabs and wide chars do not advance one column
                    // per char.
                    let dc = display_col(&doc.buffer.line(doc.caret.line), doc.caret.col, tw);
                    let pad = tw - (dc % tw);
                    doc.insert(&" ".repeat(pad));
                }
                EditEffect::Handled
            }
            s if s == KEY_Escape => {
                // Sublime's cancel: drop the extra regions, keep
                // the first one as-is (selection included).
                doc.collapse_cursors();
                EditEffect::Handled
            }
            _ => {
                let c = utf8.chars().next();
                match c {
                    Some(c) if !c.is_control() => {
                        if !auto_pair(doc, c) {
                            doc.insert(utf8);
                        }
                        EditEffect::Handled
                    }
                    _ => EditEffect::NotHandled,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_marker_planning() {
        assert_eq!(whitespace_marks("a b", 4, 0, 10), vec![(1, 1, false)]);
        // A tab is one marker spanning to the next tab stop.
        assert_eq!(whitespace_marks("\tx", 4, 0, 10), vec![(0, 4, true)]);
        assert_eq!(whitespace_marks("ab\tc", 4, 0, 10), vec![(2, 2, true)]);
        // Only the visible range is planned.
        let marks = whitespace_marks("    x", 4, 1, 3);
        assert_eq!(marks, vec![(1, 1, false), (2, 1, false)]);
        assert!(whitespace_marks("abc", 4, 0, 10).is_empty());
    }

    #[test]
    fn indent_depth() {
        assert_eq!(indent_levels("", 4), 0);
        assert_eq!(indent_levels("x", 4), 0);
        assert_eq!(indent_levels("    x", 4), 1);
        assert_eq!(indent_levels("        x", 4), 2);
        assert_eq!(indent_levels("      x", 4), 1); // partial indent
        assert_eq!(indent_levels("\tx", 4), 1);
        assert_eq!(indent_levels("\t\tx", 4), 2);
        assert_eq!(indent_levels("  \tx", 4), 1); // tab stops to 4
    }

    #[test]
    fn tab_expansion() {
        assert_eq!(expand_tabs("\tx", 4), "    x");
        assert_eq!(expand_tabs("ab\tx", 4), "ab  x");
        assert_eq!(expand_tabs("abcd\tx", 4), "abcd    x");
        assert_eq!(display_col("ab\tc", 3, 4), 4);
    }

    #[test]
    fn tab_key_inserts_to_stop() {
        let mut d = Document::from_text("t", "ab", None);
        d.set_caret(Pos::new(0, 2), false);
        handle_key(
            &mut d,
            xkbcommon::xkb::keysyms::KEY_Tab,
            false,
            false,
            false,
            "",
            4,
        );
        assert_eq!(d.text(), "ab  ");
    }

    #[test]
    fn wrap_cache_incremental_matches_rebuild() {
        let mut doc = Document::from_text("t", "aaa bbb ccc\nddd eee\nfff", None);
        let mut w = WrapCache::new();
        w.ensure(&doc, 5, 4);
        let mut seed: u64 = 31;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % n.max(1)
        };
        for step in 0..60 {
            let at = doc.buffer.pos_at(rnd(doc.buffer.char_count() + 1));
            doc.set_caret(at, false);
            if rnd(2) == 0 {
                doc.insert(["x", "\n", "longer text ", "\n\n"][rnd(4)]);
            } else {
                doc.delete_forward();
                doc.backspace();
            }
            w.ensure(&doc, 5, 4);
            let mut fresh = WrapCache::new();
            fresh.ensure(&doc, 5, 4);
            assert_eq!(w.rows, fresh.rows, "rows at step {step}");
            assert_eq!(w.starts, fresh.starts, "starts at step {step}");
        }
    }

    #[test]
    fn wrap_ranges_breaks_at_spaces() {
        assert_eq!(wrap_ranges("hello", 10), vec![(0, 5)]);
        let r = wrap_ranges("hello world foo", 8);
        assert_eq!(r[0], (0, 6)); // "hello "
        assert_eq!(r.last().unwrap().1, 15);
        // Hard break when there is no space.
        assert_eq!(wrap_ranges("abcdefghij", 4), vec![(0, 4), (4, 8), (8, 10)]);
        // A space at the row start must not produce empty rows.
        let r = wrap_ranges(" abcdefgh", 4);
        assert!(r.iter().all(|(s, e)| e > s));
    }

    #[test]
    fn wrap_cache_catches_up_on_several_edits_at_once() {
        let mut doc = Document::from_text("t", "one\ntwo\nthree\nfour\nfive", None);
        let mut w = WrapCache::new();
        w.ensure(&doc, 8, 4);
        // Two edits before the cache looks again (e.g. a multi-action
        // command such as remove-empty-lines).
        doc.remove_empty_lines();
        doc.set_caret(Pos::new(0, 0), false);
        doc.insert("X\nY\n");
        w.ensure(&doc, 8, 4);
        let mut fresh = WrapCache::new();
        fresh.ensure(&doc, 8, 4);
        assert_eq!(w.total_rows(), fresh.total_rows());
        for r in 0..fresh.total_rows() {
            assert_eq!(w.line_of_row(r), fresh.line_of_row(r), "row {r}");
        }
    }

    #[test]
    fn wrap_cache_rows_and_visual_move() {
        let doc = Document::from_text("t", "abcdefgh\nxy", None);
        let mut w = WrapCache::new();
        w.ensure(&doc, 4, 4);
        assert_eq!(w.total_rows(), 3);
        assert_eq!(w.line_of_row(0), (0, 0));
        assert_eq!(w.line_of_row(1), (0, 1));
        assert_eq!(w.line_of_row(2), (1, 0));
        // Down keeps the horizontal offset inside the next row.
        assert_eq!(
            w.visual_move(&doc, Pos::new(0, 2), false, 4, None).0,
            Pos::new(0, 6)
        );
        // Through a short row the goal column survives: down from
        // column 3 of the first row to the short "xy" row, then back up
        // to the same column it started from (not the clamped one).
        let (p, goal) = w.visual_move(&doc, Pos::new(0, 3), false, 4, None);
        assert_eq!(p, Pos::new(0, 7));
        let (p, goal) = w.visual_move(&doc, p, false, 4, goal);
        assert_eq!(p, Pos::new(1, 2), "clamped to the short row");
        assert_eq!(goal, Some(3), "goal kept across the short row");
        let (p, _) = w.visual_move(&doc, p, true, 4, goal);
        assert_eq!(p, Pos::new(0, 7), "back to the original column");
        // A revision change rebuilds the row map.
        let mut doc2 = doc;
        doc2.insert("longer ");
        w.ensure(&doc2, 4, 4);
        assert!(w.total_rows() > 2);
    }

    #[test]
    fn bracket_matching() {
        let d = Document::from_text("t", "fn main() {\n    let v = [1, (2)];\n}", None);
        // On '(': matches ')'.
        assert_eq!(
            bracket_pair(&d, Pos::new(0, 7)),
            Some((Pos::new(0, 7), Pos::new(0, 8)))
        );
        // On '{' after the caret on it: matches the final '}'.
        assert_eq!(
            bracket_pair(&d, Pos::new(0, 10)),
            Some((Pos::new(0, 10), Pos::new(2, 0)))
        );
        // Caret just after a bracket matches it too.
        assert_eq!(
            bracket_pair(&d, Pos::new(2, 1)),
            Some((Pos::new(0, 10), Pos::new(2, 0)))
        );
        // Nested brackets pair with their own level.
        assert_eq!(
            bracket_pair(&d, Pos::new(1, 12)),
            Some((Pos::new(1, 12), Pos::new(1, 19)))
        );
        // Not a bracket.
        assert_eq!(bracket_pair(&d, Pos::new(0, 0)), None);
        // Unmatched.
        let d = Document::from_text("t", "(((", None);
        assert_eq!(bracket_pair(&d, Pos::new(0, 0)), None);
        // Backward: on ')' scans left to its opener.
        let d = Document::from_text("t", "a (b) c", None);
        assert_eq!(
            bracket_pair(&d, Pos::new(0, 4)),
            Some((Pos::new(0, 2), Pos::new(0, 4)))
        );
        // Unmatched closer scans to the document start and gives up.
        let d = Document::from_text("t", "))", None);
        assert_eq!(bracket_pair(&d, Pos::new(0, 1)), None);
        // Backward match across lines.
        let d = Document::from_text("t", "{\n  x\n}", None);
        assert_eq!(
            bracket_pair(&d, Pos::new(2, 0)),
            Some((Pos::new(0, 0), Pos::new(2, 0)))
        );
    }

    #[test]
    fn offscreen_caret_not_recorded_for_overlay() {
        // Regression: recorded caret rects are repainted unclipped
        // by the blink overlay, so a caret outside the editor (a
        // secondary multi-cursor far away, or the primary after
        // scrolling past it) must not be recorded - it was painted
        // over the menubar/gutter.
        let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 200).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        let mut st = crate::ui::UiState::new();
        let mut ui = Ui::new(&ctx, &mut st);
        let text: String = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut doc = Document::from_text("t", &text, None);
        let rect = Rect::new(0.0, 0.0, 400.0, 200.0);
        let style = EditorStyle::default();
        let mut wrap = WrapCache::new();
        let mut width = WidthCache::new();
        let bookmarks = std::collections::BTreeSet::new();
        // Primary on line 0 (visible), secondary on line 90 (below).
        doc.set_caret(Pos::new(0, 0), false);
        doc.add_cursor(Pos::new(90, 0), None);
        draw(
            &mut ui,
            &doc,
            &[],
            rect,
            0.0,
            0.0,
            &style,
            true,
            true,
            None,
            &mut wrap,
            &mut width,
            false,
            &bookmarks,
            &[],
        );
        assert_eq!(ui.st.caret_rects.len(), 1, "only the visible caret");
        // Scrolled past both carets: nothing recorded.
        ui.st.caret_rects.clear();
        draw(
            &mut ui,
            &doc,
            &[],
            rect,
            500.0,
            0.0,
            &style,
            true,
            true,
            None,
            &mut wrap,
            &mut width,
            false,
            &bookmarks,
            &[],
        );
        assert!(
            ui.st.caret_rects.is_empty(),
            "off-screen carets recorded: {:?}",
            ui.st.caret_rects
        );
    }

    #[test]
    fn ensure_visible_tracks_all_carets() {
        let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 200).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        let mut st = crate::ui::UiState::new();
        let ui = Ui::new(&ctx, &mut st);
        let text: String = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut doc = Document::from_text("t", &text, None);
        let rect = Rect::new(0.0, 0.0, 400.0, 200.0);
        let style = EditorStyle::default();
        let lh = metrics(&ui, &doc, rect, &style).line_h;
        let mut scroll = 0.0;
        let mut scroll_x = 0.0;
        let mut wrap = WrapCache::new();
        // Two carets that both fit in view: scroll to their box.
        doc.set_caret(Pos::new(20, 0), false);
        doc.add_cursor(Pos::new(22, 0), None);
        ensure_visible(
            &ui,
            &doc,
            rect,
            &mut scroll,
            &mut scroll_x,
            &style,
            &mut wrap,
        );
        assert!(scroll <= 20.0 * lh + 0.01, "scroll {scroll}");
        assert!(scroll + rect.h >= 23.0 * lh - 0.01, "scroll {scroll}");
        // A caret far below the view: the set no longer fits, the
        // primary caret is followed.
        doc.add_cursor(Pos::new(90, 0), None);
        doc.set_caret(Pos::new(5, 0), false);
        scroll = 0.0;
        ensure_visible(
            &ui,
            &doc,
            rect,
            &mut scroll,
            &mut scroll_x,
            &style,
            &mut wrap,
        );
        assert!(scroll <= 5.0 * lh + 0.01);
        assert!(scroll + rect.h >= 6.0 * lh - 0.01);
    }

    #[test]
    fn hscrollbar_thumb_geometry() {
        let track = Rect::new(50.0, 100.0, 200.0, 10.0);
        assert!(hthumb_rect(track, 200.0, 0.0, 0.0).is_none());
        let t = hthumb_rect(track, 100.0, 100.0, 0.0).unwrap();
        assert_eq!(t.x, 50.0);
        assert_eq!(t.w, 100.0);
        let t = hthumb_rect(track, 100.0, 100.0, 100.0).unwrap();
        assert!((t.x - 150.0).abs() < 1e-9);
        // Clamped beyond the end and minimum grab width.
        let t = hthumb_rect(track, 100.0, 100.0, 9999.0).unwrap();
        assert!((t.x - 150.0).abs() < 1e-9);
        let t = hthumb_rect(track, 100.0, 100_000.0, 0.0).unwrap();
        assert_eq!(t.w, 24.0);
        // A track narrower than the 24px minimum grab must not panic
        // (inverted clamp bounds) - it shrinks to the track.
        let tiny = Rect::new(0.0, 0.0, 10.0, 10.0);
        let t = hthumb_rect(tiny, 5.0, 100.0, 0.0).unwrap();
        assert_eq!(t.w, 10.0);
        let t = thumb_rect(tiny, 5.0, 100.0, 0.0).unwrap();
        assert_eq!(t.h, 10.0);
    }

    #[test]
    fn readonly_blocks_edits_but_not_moves() {
        use xkbcommon::xkb::keysyms::*;
        let mut d = Document::from_text("t", "abc", None);
        d.readonly = true;
        assert_eq!(
            handle_key(&mut d, KEY_Right, false, false, false, "", 4),
            EditEffect::Handled
        );
        assert_eq!(d.caret, Pos::new(0, 1));
        for (sym, utf8) in [(KEY_x, "x"), (KEY_Return, ""), (KEY_BackSpace, "")] {
            handle_key(&mut d, sym, false, false, false, utf8, 4);
        }
        assert_eq!(d.text(), "abc");
        assert_eq!(d.caret, Pos::new(0, 1));
    }

    #[test]
    fn mapped_view_renders_offscreen() {
        let dir = std::env::temp_dir().join(format!("waypad-mapped-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.log");
        let text: String = (0..500).map(|i| format!("mapped line {i}\n")).collect();
        std::fs::write(&path, text).unwrap();
        let view = waypad_core::LineView::open(&path, 30).unwrap();
        // The view sees the whole file, not just the window.
        assert_eq!(view.line_count(), 501);
        assert_eq!(String::from_utf8_lossy(view.file.line(7)), "mapped line 7");
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 500, 300).unwrap();
        {
            let ctx = cairo::Context::new(&surf).unwrap();
            let mut st = crate::ui::UiState::new();
            let mut ui = Ui::new(&ctx, &mut st);
            draw_mapped(
                &mut ui,
                &view,
                Rect::new(0.0, 0.0, 500.0, 300.0),
                0.0,
                &EditorStyle::default(),
            );
        }
        let distinct = {
            let data = surf.data().unwrap();
            data.chunks_exact(4)
                .map(|c| [c[0], c[1], c[2], c[3]])
                .collect::<std::collections::HashSet<_>>()
        };
        assert!(distinct.len() > 3, "mapped view should paint text");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn width_cache_only_sees_the_viewport() {
        let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 400, 200).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        let mut st = crate::ui::UiState::new();
        let mut ui = Ui::new(&ctx, &mut st);
        let mut text = String::new();
        for i in 0..1000 {
            if i == 900 {
                text.push_str(&"x".repeat(5000));
            } else {
                text.push_str("short");
            }
            text.push('\n');
        }
        let doc = Document::from_text("t", &text, None);
        let mut wrap = WrapCache::new();
        let mut width = WidthCache::new();
        draw(
            &mut ui,
            &doc,
            &[],
            Rect::new(0.0, 0.0, 400.0, 200.0),
            0.0,
            0.0,
            &EditorStyle::default(),
            true,
            true,
            None,
            &mut wrap,
            &mut width,
            false,
            &std::collections::BTreeSet::new(),
            &[],
        );
        assert!(
            width.visible_max() <= 10,
            "off-screen long line leaked into the width: {}",
            width.visible_max()
        );
    }

    #[test]
    fn text_starts_after_a_pad_past_the_gutter_border() {
        let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 520, 240).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        let mut st = crate::ui::UiState::new();
        let ui = Ui::new(&ctx, &mut st);
        let doc = Document::from_text("t", "one\ntwo\nthree\n", None);
        let rect = Rect::new(10.0, 0.0, 520.0, 240.0);
        // Line numbers on: 2px pad between the gutter border
        // (rect.x + gutter_w) and the first text column.
        let style = EditorStyle::default();
        let m = metrics(&ui, &doc, rect, &style);
        assert_eq!(m.text_pad, 2.0);
        assert_eq!(m.text_x, rect.x + m.gutter_w + 2.0);
        assert_eq!(m.text_w, rect.w - m.gutter_w - 2.0);
        // Line numbers off: the 8px gutter itself is the gap.
        let mut style = EditorStyle::default();
        style.show_line_numbers = false;
        let m = metrics(&ui, &doc, rect, &style);
        assert_eq!(m.text_pad, 0.0);
        assert_eq!(m.text_x, rect.x + m.gutter_w);
    }

    #[test]
    fn wrapped_rows_paint_from_the_left_margin() {
        let mut surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 520, 240).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        let mut st = crate::ui::UiState::new();
        let mut ui = Ui::new(&ctx, &mut st);
        // One long unbroken line: every visual row is a hard wrap.
        let doc = Document::from_text("t", &"x".repeat(300), None);
        let rect = Rect::new(0.0, 0.0, 520.0, 240.0);
        let mut style = EditorStyle::default();
        style.word_wrap = true;
        let m = metrics(&ui, &doc, rect, &style);
        let mut wrap = WrapCache::new();
        let mut width = WidthCache::new();
        draw(
            &mut ui,
            &doc,
            &[],
            rect,
            0.0,
            0.0,
            &style,
            false,
            false,
            None,
            &mut wrap,
            &mut width,
            false,
            &std::collections::BTreeSet::new(),
            &[],
        );
        drop(ui);
        drop(ctx);
        surf.flush();
        let rows = wrap.total_rows();
        assert!(rows > 2, "line should wrap over several rows, got {rows}");
        // Every row must paint glyphs at the left margin. With the old
        // absolute-x drawing, continuation rows started at
        // start * char_w and the left margin stayed empty.
        let stride = surf.stride() as usize;
        let bytes: Vec<u8> = surf.data().unwrap().to_vec();
        let px = |x: usize, y: usize| -> u32 {
            let o = y * stride + x * 4;
            u32::from_ne_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]])
        };
        let bg = px(m.text_x as usize + 2, 2);
        let mut painted_rows = Vec::new();
        for r in 0..rows.min((rect.h / m.line_h) as usize) {
            let y0 = (r as f64 * m.line_h) as usize + 1;
            let y1 = ((r as f64 + 1.0) * m.line_h) as usize - 1;
            let painted = (y0..y1)
                .any(|y| (m.text_x as usize..m.text_x as usize + 40).any(|x| px(x, y) != bg));
            painted_rows.push(painted);
        }
        for (r, painted) in painted_rows.iter().enumerate() {
            assert!(painted, "visual row {r} has no text at the left margin");
        }
        let mut f = std::fs::File::create("/tmp/waypad-wrap-test.png").unwrap();
        surf.write_to_png(&mut f).unwrap();
    }

    #[test]
    fn auto_pairs_brackets_and_quotes() {
        let mut d = Document::from_text("t", "", None);
        // Opener inserts the pair, caret between.
        handle_key(&mut d, 0, false, false, false, "(", 4);
        assert_eq!(d.text(), "()");
        assert_eq!(d.caret, Pos::new(0, 1));
        // Typing the closer steps over it instead of duplicating.
        handle_key(&mut d, 0, false, false, false, ")", 4);
        assert_eq!(d.text(), "()");
        assert_eq!(d.caret, Pos::new(0, 2));
        // Quotes too.
        handle_key(&mut d, 0, false, false, false, "\"", 4);
        assert_eq!(d.text(), "()\"\"");
        // An opener with a selection wraps it.
        let mut d = Document::from_text("t", "abc", None);
        d.anchor = Some(Pos::new(0, 0));
        d.caret = Pos::new(0, 3);
        handle_key(&mut d, 0, false, false, false, "[", 4);
        assert_eq!(d.text(), "[abc]");
        assert_eq!(d.selected_text().unwrap(), "abc");
        // A closer with no matching next char is inserted normally.
        let mut d = Document::from_text("t", "", None);
        handle_key(&mut d, 0, false, false, false, ")", 4);
        assert_eq!(d.text(), ")");
        // A quote after a word is literal: "don't" must not become
        // "don''t".
        let mut d = Document::from_text("t", "don", None);
        d.set_caret(Pos::new(0, 3), false);
        handle_key(&mut d, 0, false, false, false, "'", 4);
        assert_eq!(d.text(), "don'");
        handle_key(&mut d, 0, false, false, false, "t", 4);
        assert_eq!(d.text(), "don't");
        // Typing a quote whose closer is already next steps over it.
        let mut d = Document::from_text("t", "''", None);
        d.set_caret(Pos::new(0, 1), false);
        handle_key(&mut d, 0, false, false, false, "'", 4);
        assert_eq!(d.text(), "''");
        assert_eq!(d.caret, Pos::new(0, 2));
        // Wrapping a selected word with a quote still works even
        // though the word ends in a letter, and wraps rather than
        // stepping over an adjacent closer.
        let mut d = Document::from_text("t", "hello", None);
        d.anchor = Some(Pos::new(0, 0));
        d.caret = Pos::new(0, 5);
        handle_key(&mut d, 0, false, false, false, "\"", 4);
        assert_eq!(d.text(), "\"hello\"");
        assert_eq!(d.selected_text().unwrap(), "hello");
        assert_eq!(d.caret, Pos::new(0, 6));
        // Multi-line wrapping keeps the caret before the closing
        // bracket on the last line, not after it.
        let mut d = Document::from_text("t", "ab\ncd", None);
        d.anchor = Some(Pos::new(0, 0));
        d.caret = Pos::new(1, 2);
        handle_key(&mut d, 0, false, false, false, "(", 4);
        assert_eq!(d.text(), "(ab\ncd)");
        assert_eq!(d.selection_range(), Some((Pos::new(0, 1), Pos::new(1, 2))));
    }

    #[test]
    fn select_between_brackets_op() {
        let mut d = Document::from_text("t", "fn f(a, b) {\n  body();\n}", None);
        d.set_caret(Pos::new(0, 5), false); // on '('
        assert!(select_between_brackets(&mut d));
        assert_eq!(d.selected_text().unwrap(), "a, b");
        // From the closing brace side, selects the block body.
        d.set_caret(Pos::new(2, 0), false); // caret before '}' via next_pos? caret at }
        let _ = select_between_brackets(&mut d);
        // Empty pair selects nothing.
        let mut d = Document::from_text("t", "()", None);
        d.set_caret(Pos::new(0, 0), false);
        assert!(!select_between_brackets(&mut d));
        // No bracket at the caret.
        let mut d = Document::from_text("t", "abc", None);
        assert!(!select_between_brackets(&mut d));
    }

    #[test]
    fn scrollbar_thumb_geometry() {
        let track = Rect::new(100.0, 0.0, 10.0, 100.0);
        // Everything fits: no thumb.
        assert!(thumb_rect(track, 200.0, 100.0, 0.0).is_none());
        // A quarter of the content is visible.
        let t = thumb_rect(track, 100.0, 400.0, 0.0).unwrap();
        assert_eq!(t.y, 0.0);
        assert_eq!(t.h, 25.0);
        // Fully scrolled: thumb at the bottom of the track.
        let t = thumb_rect(track, 100.0, 400.0, 300.0).unwrap();
        assert!((t.y - 75.0).abs() < 1e-9);
        // Out-of-range scroll is clamped.
        let t = thumb_rect(track, 100.0, 400.0, 9999.0).unwrap();
        assert!((t.y - 75.0).abs() < 1e-9);
        // Tiny content still gets a grabbable minimum thumb.
        let t = thumb_rect(track, 100.0, 100_000.0, 0.0).unwrap();
        assert_eq!(t.h, 24.0);
    }
}
