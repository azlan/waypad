//! Text editor view: Cairo rendering of the buffer (gutter, text,
//! selection, caret), geometric hit testing, scrolling and the
//! editing keys. All text semantics live in `waypad_core::Document`;
//! this module only maps pixels <-> positions and keys -> operations.

use waypad_core::buffer::{byte_of, char_len};
use waypad_core::{Document, Movement, Pos};

use crate::ui::{FontKind, Rect, Ui};

#[derive(Clone, Debug)]
pub struct EditorStyle {
    pub font_size: f64,
    pub tab_width: usize,
    pub show_line_numbers: bool,
}

impl Default for EditorStyle {
    fn default() -> Self {
        Self {
            font_size: 13.0,
            tab_width: 4,
            show_line_numbers: true,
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
    pub text_x: f64,
    pub text_w: f64,
    pub view_h: f64,
    pub tab_width: usize,
}

pub fn metrics(ui: &Ui, doc: &Document, rect: Rect, style: &EditorStyle) -> Metrics {
    let font_size = style.font_size;
    let text_h = ui.text_height(FontKind::Mono, font_size);
    let line_h = (text_h + 3.0).max(font_size * 1.35);
    let char_w = ui.measure("M", FontKind::Mono, font_size).max(1.0);
    let digits = doc.len_lines().max(1).to_string().len().max(3);
    let gutter_w = if style.show_line_numbers {
        digits as f64 * char_w + 16.0
    } else {
        8.0
    };
    Metrics {
        font_size,
        line_h,
        text_h,
        char_w,
        gutter_w,
        text_x: rect.x + gutter_w,
        text_w: (rect.w - gutter_w).max(10.0),
        view_h: rect.h,
        tab_width: style.tab_width,
    }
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

/// Width in pixels of the first `dcol` display columns of `expanded`.
fn x_of_display(ui: &Ui, expanded: &str, dcol: usize, font_size: f64) -> f64 {
    let n = dcol.min(char_len(expanded));
    let b = byte_of(expanded, n);
    ui.measure(&expanded[..b], FontKind::Mono, font_size)
}

pub fn clamp_scroll(ui: &Ui, doc: &Document, rect: Rect, scroll: &mut f64, style: &EditorStyle) {
    let m = metrics(ui, doc, rect, style);
    let max = (doc.len_lines() as f64 * m.line_h - rect.h).max(0.0);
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
) {
    let m = metrics(ui, doc, rect, style);
    let y0 = doc.caret.line as f64 * m.line_h;
    let y1 = y0 + m.line_h;
    if y0 < *scroll {
        *scroll = y0;
    }
    if y1 > *scroll + m.view_h {
        *scroll = y1 - m.view_h;
    }
    clamp_scroll(ui, doc, rect, scroll, style);
    let line = doc.buffer.line(doc.caret.line);
    let expanded = expand_tabs(line, style.tab_width);
    let dc = display_col(line, doc.caret.col, style.tab_width);
    let x = x_of_display(ui, &expanded, dc, style.font_size);
    if x < *scroll_x {
        *scroll_x = x;
    }
    if x > *scroll_x + m.text_w - 12.0 {
        *scroll_x = x - m.text_w + 12.0;
    }
    *scroll_x = scroll_x.max(0.0);
}

/// Which buffer position a point in the editor rect refers to.
pub fn pos_at_point(
    ui: &Ui,
    doc: &Document,
    rect: Rect,
    scroll: f64,
    scroll_x: f64,
    style: &EditorStyle,
    x: f64,
    y: f64,
) -> Pos {
    let m = metrics(ui, doc, rect, style);
    let line = ((((y - rect.y) + scroll) / m.line_h).floor().max(0.0) as usize)
        .min(doc.len_lines().saturating_sub(1));
    let line_str = doc.buffer.line(line);
    let expanded = expand_tabs(line_str, style.tab_width);
    let target = (x - m.text_x + scroll_x).max(0.0);
    // Monotonic x per column: binary search the nearest char boundary.
    let total = char_len(line_str);
    let mut lo = 0usize;
    let mut hi = total;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let dc = display_col(line_str, mid, style.tab_width);
        if x_of_display(ui, &expanded, dc, style.font_size) < target {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let cand = lo;
    let prev = cand.saturating_sub(1);
    let xc = |c: usize| {
        let dc = display_col(line_str, c, style.tab_width);
        x_of_display(ui, &expanded, dc, style.font_size)
    };
    let col = if (xc(cand) - target).abs() <= (xc(prev) - target).abs() {
        cand
    } else {
        prev
    };
    Pos::new(line, col)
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
    let thumb_h = (track.h * view / content).clamp(24.0, track.h);
    let t = (scroll / max).clamp(0.0, 1.0);
    let y = track.y + (track.h - thumb_h) * t;
    Some(Rect::new(track.x + 2.0, y, 6.0, thumb_h))
}

pub fn max_scroll(ui: &Ui, doc: &Document, rect: Rect, style: &EditorStyle) -> f64 {
    let m = metrics(ui, doc, rect, style);
    (doc.len_lines() as f64 * m.line_h - rect.h).max(0.0)
}

pub fn vscrollbar(
    ui: &Ui,
    doc: &Document,
    rect: Rect,
    scroll: f64,
    style: &EditorStyle,
) -> Option<SbGeom> {
    let m = metrics(ui, doc, rect, style);
    let content = doc.len_lines() as f64 * m.line_h;
    let track = Rect::new(
        rect.right() - 10.0,
        rect.y + 2.0,
        10.0,
        (rect.h - 4.0).max(1.0),
    );
    let thumb = thumb_rect(track, rect.h, content, scroll)?;
    Some(SbGeom { track, thumb })
}

fn rgba(c: crate::ui::Rgb, a: f64) -> (f64, f64, f64, f64) {
    (c.0, c.1, c.2, a)
}

/// Draw one editor view. `active` controls caret/current-line chrome;
/// `matches` are find-bar hits to tint (only for the active tab);
/// `syntax` enables per-line highlighting when the language is known.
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
) {
    use crate::ui::Rgb;
    let m = metrics(ui, doc, rect, style);
    let pal = ui.st.palette;
    let bg: Rgb = pal.field_bg;
    ui.fill(rect, bg);
    // Gutter.
    let gutter = Rect::new(rect.x, rect.y, m.gutter_w, rect.h);
    ui.fill(gutter, pal.window);
    ui.fill(Rect::new(m.text_x - 1.0, rect.y, 1.0, rect.h), pal.border);

    let first = (scroll / m.line_h).floor().max(0.0) as usize;
    let count = (rect.h / m.line_h).ceil() as usize + 1;
    let last = (first + count).min(doc.len_lines());
    let sel = doc.selection_range();
    let caret_line = doc.caret.line;
    let dark = pal.field_bg.0 + pal.field_bg.1 + pal.field_bg.2 < 1.5;
    let (syn_lang, mut syn_cache) = match syntax {
        Some((l, c)) => (l, Some(c)),
        None => (crate::syntax::Lang::Plain, None),
    };

    ui.ctx.save();
    ui.ctx.rectangle(m.text_x, rect.y, m.text_w, rect.h);
    let _ = ui.ctx.clip();
    for line_i in first..last {
        let y = rect.y + line_i as f64 * m.line_h - scroll;
        let line = doc.buffer.line(line_i);
        let expanded = expand_tabs(line, m.tab_width);
        if active && line_i == caret_line {
            ui.fill_rgba(
                Rect::new(m.text_x, y, m.text_w, m.line_h),
                rgba(pal.accent, 0.06),
            );
        }
        // Find-bar hits (amber wash under the selection).
        for (mlo, mhi) in matches {
            if line_i < mlo.line || line_i > mhi.line {
                continue;
            }
            let start = if line_i == mlo.line {
                display_col(line, mlo.col, m.tab_width)
            } else {
                0
            };
            let end = if line_i == mhi.line {
                display_col(line, mhi.col, m.tab_width)
            } else {
                char_len(&expanded)
            };
            if end > start {
                let x0 = m.text_x - scroll_x + x_of_display(ui, &expanded, start, m.font_size);
                let x1 = m.text_x - scroll_x + x_of_display(ui, &expanded, end, m.font_size);
                ui.fill_rgba(
                    Rect::new(
                        x0.max(m.text_x),
                        y,
                        (x1 - x0.max(m.text_x)).max(0.0),
                        m.line_h,
                    ),
                    (0.95, 0.7, 0.1, 0.28),
                );
            }
        }
        if let Some((lo, hi)) = sel {
            if line_i >= lo.line && line_i <= hi.line {
                let start = if line_i == lo.line {
                    display_col(line, lo.col, m.tab_width)
                } else {
                    0
                };
                let end = if line_i == hi.line {
                    display_col(line, hi.col, m.tab_width)
                } else {
                    char_len(&expanded)
                };
                if end > start {
                    let x0 = m.text_x - scroll_x + x_of_display(ui, &expanded, start, m.font_size);
                    let x1 = m.text_x - scroll_x + x_of_display(ui, &expanded, end, m.font_size);
                    ui.fill_rgba(
                        Rect::new(
                            x0.max(m.text_x),
                            y,
                            (x1 - x0.max(m.text_x)).max(0.0),
                            m.line_h,
                        ),
                        rgba(pal.sel_bg, 0.30),
                    );
                }
            }
        }
        let text_y = y + (m.line_h - m.text_h) / 2.0;
        if let Some(cache) = syn_cache.as_mut() {
            cache.reset_if_needed(syn_lang, doc.revision);
            cache.ensure_upto(&doc.buffer, line_i);
            let mut st = cache.start_state(line_i);
            for (s, e, kind) in crate::syntax::lex_line(syn_lang, line, &mut st) {
                if s >= e {
                    continue;
                }
                let ds = display_col(line, s, m.tab_width);
                let de = display_col(line, e.min(char_len(line)), m.tab_width);
                let seg = &expanded[byte_of(&expanded, ds)..byte_of(&expanded, de)];
                ui.text(
                    m.text_x - scroll_x + x_of_display(ui, &expanded, ds, m.font_size),
                    text_y,
                    seg,
                    FontKind::Mono,
                    m.font_size,
                    crate::syntax::color(kind, dark),
                );
            }
        } else {
            ui.text(
                m.text_x - scroll_x,
                text_y,
                &expanded,
                FontKind::Mono,
                m.font_size,
                pal.text,
            );
        }
        if style.show_line_numbers {
            let num = (line_i + 1).to_string();
            let nw = ui.measure(&num, FontKind::Sans, 12.0);
            ui.text(
                m.text_x - 8.0 - nw,
                y + (m.line_h - 15.0) / 2.0,
                &num,
                FontKind::Sans,
                12.0,
                if active && line_i == caret_line {
                    pal.text
                } else {
                    pal.text_dim
                },
            );
        }
    }
    // Caret.
    if active && blink {
        let line = doc.buffer.line(doc.caret.line);
        let expanded = expand_tabs(line, m.tab_width);
        let dc = display_col(line, doc.caret.col, m.tab_width);
        let x = m.text_x - scroll_x + x_of_display(ui, &expanded, dc, m.font_size);
        let y = rect.y + doc.caret.line as f64 * m.line_h - scroll;
        ui.fill(Rect::new(x, y + 1.0, 2.0, m.line_h - 2.0), pal.text);
    }
    let _ = ui.ctx.restore();
    // Overlay scrollbar (drawn above the text clip).
    if let Some(sb) = vscrollbar(ui, doc, rect, scroll, style) {
        let hovered = ui.hovered(sb.track);
        if hovered {
            ui.fill_rrect_rgba(sb.track, 3.0, rgba(pal.border, 0.18));
        }
        ui.fill_rrect_rgba(
            sb.thumb,
            3.0,
            rgba(pal.border_strong, if hovered { 0.95 } else { 0.55 }),
        );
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
                doc.duplicate_line();
                EditEffect::Handled
            }
            s if s == KEY_l => {
                doc.delete_lines();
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
                if doc.selection_range().is_some() {
                    doc.delete_selection();
                } else {
                    let lo = doc.buffer.word_left(doc.caret);
                    if lo < doc.caret {
                        doc.replace_range(lo, doc.caret, "");
                    }
                }
                EditEffect::Handled
            }
            s if s == KEY_Delete => {
                let hi = doc.buffer.word_right(doc.caret);
                let (lo, hi) = match doc.selection_range() {
                    Some((lo, hi)) => (lo, hi),
                    None => (doc.caret, hi),
                };
                doc.replace_range(lo, hi, "");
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
                if shift {
                    // Unindent the current line by up to one tab stop.
                    let line = doc.caret.line;
                    let start = Pos::new(line, 0);
                    let text = doc.buffer.line(line);
                    let mut n = 0;
                    for c in text.chars().take(tab_width) {
                        if c == ' ' {
                            n += 1;
                        } else if c == '\t' {
                            n += 1;
                            break;
                        } else {
                            break;
                        }
                    }
                    if n > 0 {
                        doc.replace_range(start, Pos::new(line, n), "");
                    }
                } else {
                    let pad = tab_width - (doc.caret.col % tab_width);
                    doc.insert(&" ".repeat(pad));
                }
                EditEffect::Handled
            }
            s if s == KEY_Escape => {
                doc.clear_selection();
                EditEffect::Handled
            }
            _ => {
                let c = utf8.chars().next();
                match c {
                    Some(c) if !c.is_control() => {
                        doc.insert(utf8);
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
