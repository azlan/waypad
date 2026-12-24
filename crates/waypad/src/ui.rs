//! Minimal immediate-mode widget toolkit.
//!
//! Vendored from the hhd project (`crates/hhd-wayland/src/ui.rs`,
//! MIT), reused as-is for waypad; local additions are marked
//! "waypad:" in comments (modal press gating, `focus_field`,
//! `text_height`).
//!
//! Widgets drawn directly on the surface (raw Wayland):
//! buttons, text fields,
//! combos, checkboxes/radios, menu bar with submenus, tabs,
//! dialogs, splitters and scroll regions. Input routing model:
//! App queues pointer/key events into `UiState` between frames;
//! during the draw pass widgets *claim* presses inside their
//! rects (topmost UI is drawn last and the editor checks
//! `press_claimed` / block rects before taking a press for
//! caret placement). Buttons fire on release; menu items and
//! tab headers fire on press.

use std::collections::{HashMap, VecDeque};

pub type Rgb = (f64, f64, f64);

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Self { x, y, w, h }
    }
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
    pub fn right(&self) -> f64 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f64 {
        self.y + self.h
    }
    pub fn inset(&self, m: f64) -> Rect {
        Rect::new(
            self.x + m,
            self.y + m,
            (self.w - 2.0 * m).max(0.0),
            (self.h - 2.0 * m).max(0.0),
        )
    }
}

// Theme palettes: KDE Breeze (Plasma 6) colours — light window
// #eff0f1 / view #fcfcfc / text #232629 / accent #3daee9, dark
// window #232629 / panel+button #31363b. Dark selectable in
// Options > General, like the Windows build's theme setting.
#[derive(Clone, Copy, PartialEq)]
pub struct Palette {
    pub window: Rgb,
    pub panel: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_down: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub accent: Rgb,
    pub sel_bg: Rgb,
    pub surface: Rgb,
    pub on_accent: Rgb,
    pub field_bg: Rgb,
    pub field_disabled: Rgb,
}

pub const PALETTE_LIGHT: Palette = Palette {
    window: (239.0 / 255.0, 240.0 / 255.0, 241.0 / 255.0),
    panel: (252.0 / 255.0, 252.0 / 255.0, 252.0 / 255.0),
    button: (252.0 / 255.0, 252.0 / 255.0, 252.0 / 255.0),
    button_hover: (216.0 / 255.0, 222.0 / 255.0, 228.0 / 255.0), // darkened from #e9eef1: hover must read against the #eff0f1 window bg
    button_down: (185.0 / 255.0, 217.0 / 255.0, 238.0 / 255.0),
    border: (188.0 / 255.0, 192.0 / 255.0, 196.0 / 255.0),
    border_strong: (140.0 / 255.0, 145.0 / 255.0, 150.0 / 255.0),
    text: (35.0 / 255.0, 38.0 / 255.0, 41.0 / 255.0),
    text_dim: (118.0 / 255.0, 125.0 / 255.0, 128.0 / 255.0),
    accent: (61.0 / 255.0, 174.0 / 255.0, 233.0 / 255.0),
    sel_bg: (61.0 / 255.0, 174.0 / 255.0, 233.0 / 255.0),
    surface: (252.0 / 255.0, 252.0 / 255.0, 252.0 / 255.0),
    on_accent: (1.0, 1.0, 1.0),
    field_bg: (1.0, 1.0, 1.0),
    field_disabled: (239.0 / 255.0, 240.0 / 255.0, 241.0 / 255.0),
};

pub const PALETTE_DARK: Palette = Palette {
    window: (35.0 / 255.0, 38.0 / 255.0, 41.0 / 255.0),
    panel: (49.0 / 255.0, 54.0 / 255.0, 59.0 / 255.0),
    button: (49.0 / 255.0, 54.0 / 255.0, 59.0 / 255.0),
    button_hover: (61.0 / 255.0, 68.0 / 255.0, 76.0 / 255.0),
    button_down: (38.0 / 255.0, 92.0 / 255.0, 122.0 / 255.0),
    border: (77.0 / 255.0, 84.0 / 255.0, 92.0 / 255.0),
    border_strong: (97.0 / 255.0, 104.0 / 255.0, 114.0 / 255.0),
    text: (239.0 / 255.0, 240.0 / 255.0, 241.0 / 255.0),
    text_dim: (127.0 / 255.0, 140.0 / 255.0, 141.0 / 255.0),
    accent: (61.0 / 255.0, 174.0 / 255.0, 233.0 / 255.0),
    sel_bg: (61.0 / 255.0, 174.0 / 255.0, 233.0 / 255.0),
    surface: (51.0 / 255.0, 56.0 / 255.0, 60.0 / 255.0),
    on_accent: (1.0, 1.0, 1.0),
    field_bg: (35.0 / 255.0, 38.0 / 255.0, 41.0 / 255.0),
    field_disabled: (49.0 / 255.0, 54.0 / 255.0, 59.0 / 255.0),
};

impl Default for Palette {
    fn default() -> Self {
        PALETTE_LIGHT
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum FontKind {
    Sans,
    SansBold,
    /// Italic sans: marks preview tabs.
    SansItalic,
    Mono,
    MonoBold,
}

#[derive(Clone)]
pub struct KeyEv {
    pub sym: u32,
    pub ctrl: bool,
    pub shift: bool,
    pub utf8: String,
}

#[derive(Default, Clone)]
struct FieldState {
    cursor: usize, // byte index into the string
    anchor: Option<usize>,
}

#[derive(Default)]
pub struct UiState {
    pub pointer: (f64, f64),
    pub press: Option<(f64, f64)>,
    pub right_press: Option<(f64, f64)>,
    pub middle_press: Option<(f64, f64)>,
    pub release: Option<(f64, f64)>,
    pub press_claimed: bool,
    /// This frame's press was the second half of a double-click
    /// (set by the app from its own click tracking).
    pub press_double: bool,
    pub active: Option<String>,
    pub wheel: i64,
    pub wheel_x: i64,
    /// Fractional wheel-axis accumulators (smooth scroll): a touchpad
    /// sends many sub-step deltas, which only move once they add up.
    pub wheel_y_acc: f64,
    pub wheel_x_acc: f64,
    pub keys: VecDeque<KeyEv>,
    pub focus: Option<String>,
    pub submitted: Option<String>,
    pub open_menu: Option<String>,
    pub open_submenu: Option<String>,
    pub open_combo: Option<String>,
    /// Keyboard-highlighted item in the open menu dropdown.
    pub menu_sel: Option<usize>,
    /// Keyboard-highlighted item in the open submenu.
    pub submenu_sel: Option<usize>,
    /// True when the submenu was entered by keyboard (not hover).
    pub submenu_kbd: bool,
    /// Overlay widgets (menus, combo lists, dialogs) claim presses
    /// ahead of widgets drawn earlier beneath them.
    pub claim_priority: bool,
    /// Combo dropdown registered by `combo()` this frame, drawn
    /// late by `combo_overlay()`: (id, header rect, options, current).
    pub combo_overlay: Option<(String, Rect, Vec<String>, String)>,
    pub block_rects: Vec<Rect>,
    /// Caret rects drawn this frame (even when the caret is hidden):
    /// a blink-only repaint patches the band covering these.
    pub caret_rects: Vec<Rect>,
    /// Text-field rects drawn this frame (pointer cursor shape).
    pub text_rects: Vec<Rect>,
    /// Link rects drawn this frame (hand cursor).
    pub click_rects: Vec<Rect>,
    pub scroll_regions: Vec<(String, Rect)>,
    /// While true, widgets under a modal overlay (dialog) ignore
    /// presses. The overlay itself turns it off while drawing.
    pub modal: bool,
    pub palette: Palette,
    /// Editor font family override (empty = "Monospace").
    pub font_family: String,
    /// Editor font size override (0 = per-widget default).
    pub font_size: f64,
    /// Custom font-file face (canon font_path); Mono kinds use it
    /// when set instead of the toy family name.
    pub font_face: Option<cairo::FontFace>,
    /// Cached scaled fonts per (kind, size bits). Recreating the scaled
    /// font on every text call invalidates the graphics state cache and
    /// forces glyph re-shaping; reusing one object keeps the glyph
    /// cache warm.
    font_cache: std::cell::RefCell<HashMap<(u8, u64), cairo::ScaledFont>>,
    /// Text copied with Ctrl+C/X in a field (drained by the app).
    pub clipboard_out: Option<String>,
    /// Field id requesting a paste (Ctrl+V in a field).
    pub paste_request: Option<String>,
    /// Clipboard text to splice into a field (set by the app).
    pub pending_paste: Option<(String, String)>,
    fields: HashMap<String, FieldState>,
}

impl UiState {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn on_press(&mut self, x: f64, y: f64) {
        self.press = Some((x, y));
        self.press_claimed = false;
        // A new press starts a new gesture: a widget left active by a
        // press whose release happened elsewhere must not fire when a
        // later release lands on it.
        self.active = None;
        self.submenu_kbd = false;
        self.pointer = (x, y);
    }
    pub fn on_release(&mut self, x: f64, y: f64) {
        self.release = Some((x, y));
        self.pointer = (x, y);
    }
    pub fn on_right_press(&mut self, x: f64, y: f64) {
        self.right_press = Some((x, y));
        self.pointer = (x, y);
    }
    pub fn on_middle_press(&mut self, x: f64, y: f64) {
        self.middle_press = Some((x, y));
        self.pointer = (x, y);
    }
    pub fn on_move(&mut self, x: f64, y: f64) {
        if (x, y) != self.pointer {
            self.submenu_kbd = false;
        }
        self.pointer = (x, y);
    }
    pub fn on_wheel(&mut self, steps: i64) {
        self.wheel += steps;
    }
    pub fn on_wheel_x(&mut self, steps: i64) {
        self.wheel_x += steps;
    }
    pub fn push_key(&mut self, key: KeyEv) {
        self.keys.push_back(key);
    }
    /// Give keyboard focus to a text field and place its cursor at
    /// `text_len` (byte length of the current value), optionally
    /// selecting the whole value.
    pub fn focus_field(&mut self, id: &str, text_len: usize, select_all: bool) {
        let st = self.fields.entry(id.to_string()).or_default();
        st.cursor = text_len;
        st.anchor = if select_all { Some(0) } else { None };
        self.focus = Some(id.to_string());
    }
    pub fn blocked(&self, x: f64, y: f64) -> bool {
        self.block_rects.iter().any(|r| r.contains(x, y))
    }
    /// Region (latest registered) containing the pointer, if any.
    pub fn scroll_region_at_pointer(&self) -> Option<String> {
        self.scroll_regions
            .iter()
            .rev()
            .find(|(_, r)| r.contains(self.pointer.0, self.pointer.1))
            .map(|(id, _)| id.clone())
    }
}

pub enum FieldOutcome {
    None,
    Changed,
    Submitted,
    Cancelled,
}

impl PartialEq for FieldOutcome {
    fn eq(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (FieldOutcome::None, FieldOutcome::None)
                | (FieldOutcome::Changed, FieldOutcome::Changed)
                | (FieldOutcome::Submitted, FieldOutcome::Submitted)
                | (FieldOutcome::Cancelled, FieldOutcome::Cancelled)
        )
    }
}

pub struct MenuHit {
    pub path: Vec<String>,
}

pub enum MenuItem {
    Action {
        label: String,
        shortcut: &'static str,
        enabled: bool,
        check: Option<bool>,
    },
    Separator,
    Submenu {
        label: String,
        items: Vec<MenuItem>,
    },
}

pub struct MenuDef {
    pub label: &'static str,
    pub items: Vec<MenuItem>,
}

impl MenuItem {
    pub fn action(label: &str, shortcut: &'static str) -> MenuItem {
        MenuItem::Action {
            label: label.to_string(),
            shortcut,
            enabled: true,
            check: None,
        }
    }
    pub fn action_enabled(label: &str, sc: &'static str, enabled: bool) -> MenuItem {
        MenuItem::Action {
            label: label.to_string(),
            shortcut: sc,
            enabled,
            check: None,
        }
    }
    pub fn check(label: &str, on: bool) -> MenuItem {
        MenuItem::Action {
            label: label.to_string(),
            shortcut: "",
            enabled: true,
            check: Some(on),
        }
    }
    pub fn check_sc(label: &str, shortcut: &'static str, on: bool) -> MenuItem {
        MenuItem::Action {
            label: label.to_string(),
            shortcut,
            enabled: true,
            check: Some(on),
        }
    }
    pub fn radio(label: &str, on: bool) -> MenuItem {
        MenuItem::Action {
            label: label.to_string(),
            shortcut: "",
            enabled: true,
            check: Some(on),
        }
    }
    pub fn sep() -> MenuItem {
        MenuItem::Separator
    }
    pub fn sub(label: &str, items: Vec<MenuItem>) -> MenuItem {
        MenuItem::Submenu {
            label: label.to_string(),
            items,
        }
    }
}

pub struct Ui<'a> {
    pub ctx: &'a cairo::Context,
    pub st: &'a mut UiState,
}

const ITEM_H: f64 = 24.0;

impl<'a> Ui<'a> {
    pub fn new(ctx: &'a cairo::Context, st: &'a mut UiState) -> Self {
        Self { ctx, st }
    }

    pub fn begin_frame(&mut self) {
        self.st.block_rects.clear();
        self.st.caret_rects.clear();
        self.st.scroll_regions.clear();
        self.st.text_rects.clear();
        self.st.click_rects.clear();
        self.st.press_claimed = false;
        self.st.press_double = false;
        self.st.claim_priority = false;
    }

    pub fn end_frame(&mut self) {
        if self.st.release.is_some() {
            // Every widget had its chance to see the release this
            // frame: the press gesture is over either way.
            self.st.active = None;
        }
        self.st.press = None;
        self.st.right_press = None;
        self.st.middle_press = None;
        self.st.release = None;
        self.st.wheel = 0;
        self.st.wheel_x = 0;
        self.st.keys.clear();
    }

    // ---- drawing primitives ----

    fn set_font(&self, kind: FontKind, size: f64) {
        let sz = match kind {
            FontKind::Mono | FontKind::MonoBold if self.st.font_size > 0.0 => self.st.font_size,
            _ => size,
        };
        if let Some(sf) = self.scaled_font(kind, sz) {
            self.ctx.set_scaled_font(&sf);
            return;
        }
        match kind {
            FontKind::Sans => {
                self.ctx.set_font_size(size);
                self.ctx.select_font_face(
                    "Sans",
                    cairo::FontSlant::Normal,
                    cairo::FontWeight::Normal,
                )
            }
            FontKind::SansBold => {
                self.ctx.set_font_size(size);
                self.ctx
                    .select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold)
            }
            FontKind::SansItalic => {
                self.ctx.set_font_size(size);
                self.ctx.select_font_face(
                    "Sans",
                    cairo::FontSlant::Italic,
                    cairo::FontWeight::Normal,
                )
            }
            FontKind::Mono => {
                let sz = if self.st.font_size > 0.0 {
                    self.st.font_size
                } else {
                    size
                };
                self.ctx.set_font_size(sz);
                if let Some(face) = &self.st.font_face {
                    self.ctx.set_font_face(face);
                } else {
                    let fam: &str = if self.st.font_family.is_empty() {
                        "Monospace"
                    } else {
                        &self.st.font_family
                    };
                    self.ctx.select_font_face(
                        fam,
                        cairo::FontSlant::Normal,
                        cairo::FontWeight::Normal,
                    )
                }
            }
            FontKind::MonoBold => {
                let sz = if self.st.font_size > 0.0 {
                    self.st.font_size
                } else {
                    size
                };
                self.ctx.set_font_size(sz);
                if let Some(face) = &self.st.font_face {
                    // Single face from the file; no synthetic bold
                    // in the FreeType font backend.
                    self.ctx.set_font_face(face);
                } else {
                    let fam: &str = if self.st.font_family.is_empty() {
                        "Monospace"
                    } else {
                        &self.st.font_family
                    };
                    self.ctx.select_font_face(
                        fam,
                        cairo::FontSlant::Normal,
                        cairo::FontWeight::Bold,
                    )
                }
            }
        }
    }

    /// Scaled font for a (kind, size), built once and reused.
    fn scaled_font(&self, kind: FontKind, size: f64) -> Option<cairo::ScaledFont> {
        let key = (kind as u8, size.to_bits());
        if let Some(sf) = self.st.font_cache.borrow().get(&key) {
            return Some(sf.clone());
        }
        let face = match kind {
            FontKind::Sans => cairo::FontFace::toy_create(
                "Sans",
                cairo::FontSlant::Normal,
                cairo::FontWeight::Normal,
            ),
            FontKind::SansBold => cairo::FontFace::toy_create(
                "Sans",
                cairo::FontSlant::Normal,
                cairo::FontWeight::Bold,
            ),
            FontKind::SansItalic => cairo::FontFace::toy_create(
                "Sans",
                cairo::FontSlant::Italic,
                cairo::FontWeight::Normal,
            ),
            FontKind::Mono | FontKind::MonoBold => {
                if let Some(face) = &self.st.font_face {
                    Ok(face.clone())
                } else {
                    let fam: &str = if self.st.font_family.is_empty() {
                        "Monospace"
                    } else {
                        &self.st.font_family
                    };
                    let weight = if kind == FontKind::MonoBold {
                        cairo::FontWeight::Bold
                    } else {
                        cairo::FontWeight::Normal
                    };
                    cairo::FontFace::toy_create(fam, cairo::FontSlant::Normal, weight)
                }
            }
        }
        .ok()?;
        let m = cairo::Matrix::new(size, 0.0, 0.0, size, 0.0, 0.0);
        let opts = cairo::FontOptions::new().ok()?;
        let sf = cairo::ScaledFont::new(&face, &m, &cairo::Matrix::identity(), &opts).ok()?;
        self.st.font_cache.borrow_mut().insert(key, sf.clone());
        Some(sf)
    }

    /// cairo text calls take NUL-terminated strings and cairo-rs
    /// panics on embedded NULs — but loaded files and pastes can
    /// legitimately contain them. Swap NULs for U+FFFD at this
    /// single choke point; `measure` and `text` both apply it, so
    /// layout stays consistent with what is drawn.
    fn cairo_safe(s: &str) -> std::borrow::Cow<'_, str> {
        if s.contains('\0') {
            std::borrow::Cow::Owned(s.replace('\0', "\u{fffd}"))
        } else {
            std::borrow::Cow::Borrowed(s)
        }
    }

    pub fn measure(&self, s: &str, kind: FontKind, size: f64) -> f64 {
        self.set_font(kind, size);
        self.ctx
            .text_extents(&Self::cairo_safe(s))
            .map(|e| e.x_advance())
            .unwrap_or(0.0)
    }

    /// Height of the font's line box (for row metrics).
    pub fn text_height(&self, kind: FontKind, size: f64) -> f64 {
        self.set_font(kind, size);
        self.ctx
            .font_extents()
            .map(|e| e.height())
            .unwrap_or(size * 1.38)
    }

    pub fn fill(&self, r: Rect, rgb: Rgb) {
        self.ctx.set_source_rgb(rgb.0, rgb.1, rgb.2);
        self.ctx.rectangle(r.x, r.y, r.w, r.h);
        let _ = self.ctx.fill();
    }

    pub fn fill_rgba(&self, r: Rect, rgba: (f64, f64, f64, f64)) {
        self.ctx.set_source_rgba(rgba.0, rgba.1, rgba.2, rgba.3);
        self.ctx.rectangle(r.x, r.y, r.w, r.h);
        let _ = self.ctx.fill();
    }

    #[allow(dead_code)]
    pub fn stroke(&self, r: Rect, rgb: Rgb, width: f64) {
        self.ctx.set_source_rgb(rgb.0, rgb.1, rgb.2);
        self.ctx.set_line_width(width);
        self.ctx.rectangle(
            r.x + width / 2.0,
            r.y + width / 2.0,
            (r.w - width).max(0.0),
            (r.h - width).max(0.0),
        );
        let _ = self.ctx.stroke();
    }

    /// Rounded-rect path (Breeze corners: buttons/fields 4px,
    /// menus 6px, dialogs 8px).
    pub fn rrect_path(&self, r: Rect, radius: f64) {
        let rad = radius.min(r.w / 2.0).min(r.h / 2.0).max(0.0);
        let (x, y, w, h) = (r.x, r.y, r.w, r.h);
        self.ctx.new_path();
        self.ctx.move_to(x + rad, y);
        self.ctx.line_to(x + w - rad, y);
        self.ctx
            .arc(x + w - rad, y + rad, rad, -std::f64::consts::FRAC_PI_2, 0.0);
        self.ctx.line_to(x + w, y + h - rad);
        self.ctx.arc(
            x + w - rad,
            y + h - rad,
            rad,
            0.0,
            std::f64::consts::FRAC_PI_2,
        );
        self.ctx.line_to(x + rad, y + h);
        self.ctx.arc(
            x + rad,
            y + h - rad,
            rad,
            std::f64::consts::FRAC_PI_2,
            std::f64::consts::PI,
        );
        self.ctx.line_to(x, y + rad);
        self.ctx.arc(
            x + rad,
            y + rad,
            rad,
            std::f64::consts::PI,
            std::f64::consts::TAU * 0.75,
        ); // 3PI/2 = top point; TAU would sweep 180deg and chord a flap
        self.ctx.close_path();
    }

    pub fn fill_rrect(&self, r: Rect, radius: f64, rgb: Rgb) {
        self.ctx.set_source_rgb(rgb.0, rgb.1, rgb.2);
        self.rrect_path(r, radius);
        let _ = self.ctx.fill();
    }

    pub fn fill_rrect_rgba(&self, r: Rect, radius: f64, rgba: (f64, f64, f64, f64)) {
        self.ctx.set_source_rgba(rgba.0, rgba.1, rgba.2, rgba.3);
        self.rrect_path(r, radius);
        let _ = self.ctx.fill();
    }

    pub fn stroke_rrect(&self, r: Rect, radius: f64, rgb: Rgb, width: f64) {
        self.ctx.set_source_rgb(rgb.0, rgb.1, rgb.2);
        self.ctx.set_line_width(width);
        self.rrect_path(r.inset(width / 2.0), radius);
        let _ = self.ctx.stroke();
    }

    pub fn stroke_rrect_rgba(&self, r: Rect, radius: f64, rgba: (f64, f64, f64, f64), width: f64) {
        self.ctx.set_source_rgba(rgba.0, rgba.1, rgba.2, rgba.3);
        self.ctx.set_line_width(width);
        self.rrect_path(r.inset(width / 2.0), radius);
        let _ = self.ctx.stroke();
    }

    /// Soft drop shadow for floating panels (menus, dialogs,
    /// combo lists): layered translucent rounded rects peeking
    /// out below the panel. Draw before the panel fill.
    pub fn panel_shadow(&self, r: Rect, radius: f64) {
        for (grow, dy, a) in [(3.0, 4.0, 0.05), (2.0, 2.5, 0.07), (1.0, 1.5, 0.09)] {
            let sr = Rect::new(
                r.x - grow,
                r.y - grow + dy,
                r.w + 2.0 * grow,
                r.h + 2.0 * grow,
            );
            self.fill_rrect_rgba(sr, radius + grow, (0.0, 0.0, 0.0, a));
        }
    }

    pub fn hline(&self, x0: f64, x1: f64, y: f64, rgb: Rgb) {
        self.ctx.set_source_rgb(rgb.0, rgb.1, rgb.2);
        self.ctx.set_line_width(1.0);
        self.ctx.move_to(x0, y);
        self.ctx.line_to(x1, y);
        let _ = self.ctx.stroke();
    }

    /// Draw text with its line box top at `y` (baseline at the
    /// font ascent). Use `line_top` to centre that line box
    /// inside a widget rect.
    pub fn text(&self, x: f64, y: f64, s: &str, kind: FontKind, size: f64, rgb: Rgb) {
        self.set_font(kind, size);
        let asc = self
            .ctx
            .font_extents()
            .map(|e| e.ascent())
            .unwrap_or(size * 1.08);
        self.ctx.set_source_rgb(rgb.0, rgb.1, rgb.2);
        self.ctx.move_to(x, y + asc);
        let _ = self.ctx.show_text(&Self::cairo_safe(s));
    }

    /// Top y that vertically centres the font's line box
    /// (measured height, e.g. 18px at 13px font size, not a
    /// hardcoded 16) inside `r`, for use with `text()`.
    pub fn line_top(&self, r: Rect, size: f64) -> f64 {
        self.set_font(FontKind::Sans, size);
        let h = self
            .ctx
            .font_extents()
            .map(|e| e.height())
            .unwrap_or(size * 1.38);
        r.y + (r.h - h) / 2.0
    }

    // ---- interaction core ----

    pub fn hovered(&self, r: Rect) -> bool {
        r.contains(self.st.pointer.0, self.st.pointer.1)
    }

    /// Claim a queued press inside `r` for `id` (once per frame,
    /// unless overlay priority is active).
    fn claim_press(&mut self, id: &str, r: Rect) -> bool {
        if self.st.modal {
            return false;
        }
        if self.st.press_claimed && !self.st.claim_priority {
            return false;
        }
        // Overlay rects registered before this widget draws (e.g. an
        // open menu dropdown pre-blocked right after the menu bar)
        // steal the press from widgets underneath the overlay.
        if !self.st.claim_priority {
            if let Some((px, py)) = self.st.press {
                if self.st.block_rects.iter().any(|br| br.contains(px, py)) {
                    return false;
                }
            }
        }
        if let Some((px, py)) = self.st.press {
            if r.contains(px, py) {
                self.st.press_claimed = true;
                self.st.active = Some(id.to_string());
                return true;
            }
        }
        false
    }

    fn released_inside(&self, id: &str, r: Rect) -> bool {
        self.st.active.as_deref() == Some(id)
            && self.st.release.is_some_and(|(px, py)| r.contains(px, py))
    }

    /// Invisible clickable area; returns true on click (release).
    pub fn clickable(&mut self, id: &str, r: Rect) -> bool {
        self.claim_press(id, r);
        if self.released_inside(id, r) {
            self.st.active = None;
            return true;
        }
        false
    }

    /// Press-activated hit area (tab headers): fires on
    /// mouse-down, like QTabBar, instead of on release —
    /// release-activation feels laggy for tab switching.
    pub fn pressed(&mut self, id: &str, r: Rect) -> bool {
        let hit = self.claim_press(id, r);
        if hit {
            self.st.active = None;
        }
        hit
    }

    /// Register `r` as a hyperlink (hand cursor). Buttons,
    /// tabs and other clickables deliberately keep the arrow,
    /// like Qt/Breeze — the hand is for links only.
    pub fn link(&mut self, r: Rect) {
        self.st.click_rects.push(r);
    }

    /// Register `r` as blocking editor clicks beneath (checked
    /// post-frame via `blocked()`). Deliberately does NOT claim
    /// the press: widgets drawn inside the rect (dialog content,
    /// menu items) must still receive it.
    pub fn block_press(&mut self, r: Rect) {
        self.st.block_rects.push(r);
    }

    pub fn register_scroll(&mut self, id: &str, r: Rect) {
        self.st.scroll_regions.push((id.to_string(), r));
    }

    // ---- widgets ----

    pub fn button(&mut self, id: &str, r: Rect, label: &str, enabled: bool) -> bool {
        self.button_styled(id, r, label, enabled, false)
    }

    /// Flat toolbar button (Breeze tool buttons: transparent,
    /// raised rounded fill only on hover/press).
    pub fn tool_button(&mut self, id: &str, r: Rect, label: &str, enabled: bool) -> bool {
        self.button_styled(id, r, label, enabled, true)
    }

    fn button_styled(
        &mut self,
        id: &str,
        r: Rect,
        label: &str,
        enabled: bool,
        ghost: bool,
    ) -> bool {
        let hovered = enabled && self.hovered(r);
        let pressed = enabled && self.st.active.as_deref() == Some(id);
        let claimed = enabled && self.claim_press(id, r);
        let _ = claimed;
        if enabled {}
        // Close glyphs (tab ×, dialog ×) are ghost buttons in
        // Breeze: no face, rounded hover wash only.
        let is_close = label == "×";
        if is_close || ghost {
            if pressed {
                self.fill_rrect(r, 4.0, self.st.palette.button_down);
            } else if hovered {
                self.fill_rrect(r, 4.0, self.st.palette.button_hover);
            }
            if ghost && !is_close && hovered {
                self.stroke_rrect(r, 4.0, self.st.palette.border, 1.0);
            }
        } else {
            let bg = if !enabled {
                self.st.palette.field_disabled
            } else if pressed {
                self.st.palette.button_down
            } else if hovered {
                self.st.palette.button_hover
            } else {
                self.st.palette.button
            };
            self.fill_rrect(r, 4.0, bg);
            self.stroke_rrect(
                r,
                4.0,
                if hovered {
                    self.st.palette.border_strong
                } else {
                    self.st.palette.border
                },
                1.0,
            );
        }
        let fg = if !enabled {
            self.st.palette.text_dim
        } else if is_close && !hovered && !pressed {
            self.st.palette.text_dim
        } else {
            self.st.palette.text
        };
        // Close glyphs: larger, and centred on the ink box
        // rather than the generic 16px label shift.
        let (fs, ty) = if is_close {
            let fs = 17.0;
            self.set_font(FontKind::Sans, fs);
            let asc = self
                .ctx
                .font_extents()
                .map(|e| e.ascent())
                .unwrap_or(fs * 1.08);
            let ink_cy = self
                .ctx
                .text_extents(&Self::cairo_safe(label))
                .map(|e| e.y_bearing() + e.height() / 2.0)
                .unwrap_or(0.0);
            (fs, r.y + r.h / 2.0 - asc - ink_cy)
        } else {
            (13.0, self.line_top(r, 13.0))
        };
        let tw = self.measure(label, FontKind::Sans, fs);
        self.text(r.x + (r.w - tw) / 2.0, ty, label, FontKind::Sans, fs, fg);
        if enabled && self.released_inside(id, r) {
            self.st.active = None;
            self.st.focus = None;
            return true;
        }
        false
    }

    /// Segmented-toggle button (e.g. inspector LE/BE): the
    /// active segment is filled accent-blue with white text.
    pub fn segmented_button(&mut self, id: &str, r: Rect, label: &str, active: bool) -> bool {
        let claimed = self.claim_press(id, r);
        let _ = claimed;
        let hovered = self.hovered(r);
        let pressed = self.st.active.as_deref() == Some(id);
        let fg = if active {
            self.fill_rrect(r, 4.0, self.st.palette.accent);
            self.st.palette.on_accent
        } else {
            if pressed {
                self.fill_rrect(r, 4.0, self.st.palette.button_down);
            } else if hovered {
                self.fill_rrect(r, 4.0, self.st.palette.button_hover);
            }
            self.st.palette.text
        };
        let tw = self.measure(label, FontKind::Sans, 13.0);
        self.text(
            r.x + (r.w - tw) / 2.0,
            self.line_top(r, 13.0),
            label,
            FontKind::Sans,
            13.0,
            fg,
        );
        if self.released_inside(id, r) {
            self.st.active = None;
            return true;
        }
        false
    }

    pub fn checkbox(&mut self, id: &str, r: Rect, label: &str, value: &mut bool) -> bool {
        // Claim the press (sets active); the click fires on
        // release-inside in a later frame, like buttons. Gating
        // on this frame's claim broke slow (human) clicks.
        self.claim_press(id, r);
        // Breeze checkbox: rounded box, accent-filled with a
        // white tick when checked; accent border on hover.
        let box_r = Rect::new(r.x + 1.0, r.y + (r.h - 16.0) / 2.0, 16.0, 16.0);
        let hov = self.hovered(r);
        if *value {
            self.fill_rrect(box_r, 3.5, self.st.palette.accent);
            let c = self.st.palette.on_accent;
            self.ctx.set_source_rgb(c.0, c.1, c.2);
            self.ctx.set_line_width(1.8);
            self.ctx.move_to(box_r.x + 3.5, box_r.y + 8.5);
            self.ctx.line_to(box_r.x + 6.5, box_r.y + 11.5);
            self.ctx.line_to(box_r.x + 12.5, box_r.y + 4.0);
            let _ = self.ctx.stroke();
        } else {
            self.fill_rrect(box_r, 3.5, self.st.palette.field_bg);
            self.stroke_rrect(
                box_r,
                3.5,
                if hov {
                    self.st.palette.accent
                } else {
                    self.st.palette.border_strong
                },
                1.0,
            );
        }
        self.text(
            r.x + 20.0,
            self.line_top(r, 13.0),
            label,
            FontKind::Sans,
            13.0,
            self.st.palette.text,
        );
        let clicked = self.released_inside(id, r);
        if clicked {
            *value = !*value;
            self.st.active = None;
        }
        clicked
    }

    #[allow(dead_code)]
    pub fn radio(&mut self, id: &str, r: Rect, label: &str, selected: bool) -> bool {
        // Fire on release-inside (see checkbox note).
        self.claim_press(id, r);
        let c = (r.x + 8.0, r.y + r.h / 2.0);
        let surf = self.st.palette.field_bg;
        self.ctx.set_source_rgb(surf.0, surf.1, surf.2);
        self.ctx.arc(c.0, c.1, 7.0, 0.0, std::f64::consts::TAU);
        let _ = self.ctx.fill();
        self.ctx.set_source_rgb(
            self.st.palette.border_strong.0,
            self.st.palette.border_strong.1,
            self.st.palette.border_strong.2,
        );
        self.ctx.set_line_width(1.0);
        self.ctx.arc(c.0, c.1, 7.0, 0.0, std::f64::consts::TAU);
        let _ = self.ctx.stroke();
        if selected {
            let tc = self.st.palette.accent;
            self.ctx.set_source_rgb(tc.0, tc.1, tc.2);
            self.ctx.arc(c.0, c.1, 3.2, 0.0, std::f64::consts::TAU);
            let _ = self.ctx.fill();
        }
        self.text(
            r.x + 20.0,
            self.line_top(r, 13.0),
            label,
            FontKind::Sans,
            13.0,
            self.st.palette.text,
        );
        let clicked = self.released_inside(id, r);
        if clicked {
            self.st.active = None;
        }
        clicked
    }

    /// Single-line text field. Keyboard edits are applied when the
    /// field has focus (focus set by clicking it). Returns outcome.
    pub fn text_field(
        &mut self,
        id: &str,
        r: Rect,
        value: &mut String,
        enabled: bool,
    ) -> FieldOutcome {
        self.text_field_impl(id, r, value, enabled, true)
    }

    fn text_field_impl(
        &mut self,
        id: &str,
        r: Rect,
        value: &mut String,
        enabled: bool,
        chrome: bool,
    ) -> FieldOutcome {
        use xkbcommon::xkb::keysyms::*;
        self.st.text_rects.push(r);
        // The stored cursor/anchor may not be on a char boundary: a
        // caller can pass a length in the wrong unit (`focus_field` takes
        // bytes) and the value can be rewritten under the cursor (the
        // file picker's row click). Every slice below assumes a boundary.
        if let Some(st) = self.st.fields.get_mut(id) {
            st.cursor = floor_char_boundary(value, st.cursor);
            if let Some(a) = st.anchor {
                st.anchor = Some(floor_char_boundary(value, a));
            }
        }
        if enabled {
            self.claim_press(id, r);
            if self.st.active.as_deref() == Some(id) {
                self.st.focus = Some(id.to_string());
                // Click-to-position: cursor at the char boundary
                // nearest the press X (accounting for scroll dx).
                // Computed before borrowing the field state.
                let mut new_cursor = value.len();
                if let Some((px, _)) = self.st.press {
                    let avail0 = (r.w - 10.0).max(10.0);
                    let w_before = self.measure(value, FontKind::Sans, 13.0);
                    let dx = if w_before > avail0 {
                        avail0 - w_before
                    } else {
                        0.0
                    };
                    let target = (px - r.x - 5.0 - dx).max(0.0);
                    let mut bestd = f64::MAX;
                    let mut idx = 0usize;
                    loop {
                        let d = (self.measure(&value[..idx], FontKind::Sans, 13.0) - target).abs();
                        if d < bestd {
                            bestd = d;
                            new_cursor = idx;
                        }
                        if idx >= value.len() {
                            break;
                        }
                        idx = next_char_boundary(value, idx);
                    }
                }
                let st = self.st.fields.entry(id.to_string()).or_default();
                st.cursor = new_cursor;
                st.anchor = None;
                self.st.active = None;
            }
        }
        let focused = enabled && self.st.focus.as_deref() == Some(id);
        let bg = if enabled {
            self.st.palette.field_bg
        } else {
            self.st.palette.field_disabled
        };
        // Breeze field: rounded, accent border + soft glow when focused.
        // (Skipped for chrome=false: the caller draws its own shell,
        // e.g. combo_edit's combo border.)
        if chrome {
            if focused {
                let a = self.st.palette.accent;
                self.stroke_rrect_rgba(r.inset(-1.5), 5.5, (a.0, a.1, a.2, 0.35), 1.5);
            }
            self.fill_rrect(r, 4.0, bg);
            self.stroke_rrect(
                r,
                4.0,
                if focused {
                    self.st.palette.accent
                } else {
                    self.st.palette.border
                },
                if focused { 1.6 } else { 1.0 },
            );
        }

        let mut outcome = FieldOutcome::None;
        if focused && !self.st.modal {
            // A field under a modal dialog must not eat its keys (the
            // find bar stays focused while About/Message dialogs open).
            // Extract app-delivered paste text before borrowing st.
            let paste_text = if self
                .st
                .pending_paste
                .as_ref()
                .is_some_and(|(fid, _)| fid == id)
            {
                Some(self.st.pending_paste.take().unwrap().1)
            } else {
                None
            };
            let st = self.st.fields.entry(id.to_string()).or_default();
            if st.cursor > value.len() {
                st.cursor = value.len();
            }
            if st.anchor.is_some_and(|a| a > value.len()) {
                st.anchor = Some(value.len());
            }
            let sel_range = |st: &FieldState, len: usize| -> (usize, usize) {
                match st.anchor {
                    Some(a) => (a.min(st.cursor).min(len), a.max(st.cursor).min(len)),
                    None => (st.cursor.min(len), st.cursor.min(len)),
                }
            };
            // Splice clipboard text delivered by the app (Ctrl+V).
            if let Some(text) = paste_text {
                let (lo, hi) = sel_range(st, value.len());
                value.replace_range(lo..hi, &text);
                st.cursor = lo + text.len();
                st.anchor = None;
                outcome = FieldOutcome::Changed;
            }
            let mut keys: Vec<KeyEv> = Vec::new();
            while let Some(k) = self.st.keys.pop_front() {
                keys.push(k);
            }
            let mut clip_out: Option<String> = None;
            let mut paste_req = false;
            for k in keys {
                if k.ctrl {
                    match k.sym {
                        s if s == KEY_a => {
                            st.anchor = Some(0);
                            st.cursor = value.len();
                        }
                        s if s == KEY_c => {
                            let (lo, hi) = sel_range(st, value.len());
                            if lo < hi {
                                clip_out = Some(value[lo..hi].to_string());
                            }
                        }
                        s if s == KEY_x => {
                            let (lo, hi) = sel_range(st, value.len());
                            if lo < hi {
                                clip_out = Some(value[lo..hi].to_string());
                                value.replace_range(lo..hi, "");
                                st.cursor = lo;
                                st.anchor = None;
                                outcome = FieldOutcome::Changed;
                            }
                        }
                        s if s == KEY_v => {
                            paste_req = true;
                        }
                        _ => {}
                    }
                    continue;
                }
                match k.sym {
                    s if s == KEY_Escape => {
                        self.st.focus = None;
                        outcome = FieldOutcome::Cancelled;
                    }
                    s if s == KEY_Return || s == KEY_KP_Enter => {
                        outcome = FieldOutcome::Submitted;
                    }
                    s if s == KEY_BackSpace => {
                        let (lo, hi) = sel_range(st, value.len());
                        if lo < hi {
                            value.replace_range(lo..hi, "");
                            st.cursor = lo;
                        } else if st.cursor > 0 {
                            let prev = prev_char_boundary(value, st.cursor);
                            value.replace_range(prev..st.cursor, "");
                            st.cursor = prev;
                        }
                        st.anchor = None;
                        outcome = FieldOutcome::Changed;
                    }
                    s if s == KEY_Delete => {
                        let (lo, hi) = sel_range(st, value.len());
                        if lo < hi {
                            value.replace_range(lo..hi, "");
                            st.cursor = lo;
                        } else if st.cursor < value.len() {
                            let next = next_char_boundary(value, st.cursor);
                            value.replace_range(st.cursor..next, "");
                        }
                        st.anchor = None;
                        outcome = FieldOutcome::Changed;
                    }
                    s if s == KEY_Left => {
                        if k.shift {
                            if st.anchor.is_none() {
                                st.anchor = Some(st.cursor);
                            }
                            st.cursor = prev_char_boundary(value, st.cursor);
                        } else if st.anchor.is_some() {
                            let (lo, _) = sel_range(st, value.len());
                            st.cursor = lo;
                            st.anchor = None;
                        } else {
                            st.cursor = prev_char_boundary(value, st.cursor);
                        }
                    }
                    s if s == KEY_Right => {
                        if k.shift {
                            if st.anchor.is_none() {
                                st.anchor = Some(st.cursor);
                            }
                            st.cursor = next_char_boundary(value, st.cursor);
                        } else if st.anchor.is_some() {
                            let (_, hi) = sel_range(st, value.len());
                            st.cursor = hi;
                            st.anchor = None;
                        } else {
                            st.cursor = next_char_boundary(value, st.cursor);
                        }
                    }
                    s if s == KEY_Home => {
                        if k.shift && st.anchor.is_none() {
                            st.anchor = Some(st.cursor);
                        }
                        st.cursor = 0;
                        if !k.shift {
                            st.anchor = None;
                        }
                    }
                    s if s == KEY_End => {
                        if k.shift && st.anchor.is_none() {
                            st.anchor = Some(st.cursor);
                        }
                        st.cursor = value.len();
                        if !k.shift {
                            st.anchor = None;
                        }
                    }
                    _ => {
                        // A key can carry more than one char (IME commit,
                        // compose sequences): splice all of it, not just
                        // the first char.
                        let text: String = k.utf8.chars().filter(|c| !c.is_control()).collect();
                        if !text.is_empty() {
                            let (lo, hi) = sel_range(st, value.len());
                            value.replace_range(lo..hi, &text);
                            st.cursor = lo + text.len();
                            st.anchor = None;
                            outcome = FieldOutcome::Changed;
                        }
                    }
                }
            }
            if let Some(t) = clip_out {
                self.st.clipboard_out = Some(t);
            }
            if paste_req {
                self.st.paste_request = Some(id.to_string());
            }
            if matches!(outcome, FieldOutcome::Submitted) {
                self.st.submitted = Some(id.to_string());
            }
        }

        // draw text with horizontal scrolling to keep cursor visible
        let avail = (r.w - 10.0).max(10.0);
        let (cursor, anchor) = {
            let st = self.st.fields.entry(id.to_string()).or_default();
            (st.cursor.min(value.len()), st.anchor)
        };
        let w_before = self.measure(&value[..cursor], FontKind::Sans, 13.0);
        let w_total = self.measure(value, FontKind::Sans, 13.0);
        let mut dx = 0.0f64;
        if w_before > avail {
            dx = avail - w_before;
        }
        if w_total + dx < avail && w_total > avail {
            dx = (avail - w_total).max(dx);
        }
        let _ = self.ctx.save();
        self.ctx
            .rectangle(r.x + 1.0, r.y + 1.0, r.w - 2.0, r.h - 2.0);
        let _ = self.ctx.clip();
        // selection highlight (clipped to the field)
        if let Some(a) = anchor {
            let (lo, hi) = (a.min(cursor), a.max(cursor).min(value.len()));
            if lo < hi {
                let x0 = r.x + 5.0 + self.measure(&value[..lo], FontKind::Sans, 13.0) + dx;
                let x1 = r.x + 5.0 + self.measure(&value[..hi], FontKind::Sans, 13.0) + dx;
                self.fill_rrect(
                    Rect::new(
                        x0.max(r.x + 1.0),
                        r.y + 2.0,
                        (x1 - x0.max(r.x + 1.0)).max(0.0),
                        r.h - 4.0,
                    ),
                    2.0,
                    self.st.palette.sel_bg,
                );
            }
        }
        let fg = if enabled {
            self.st.palette.text
        } else {
            self.st.palette.text_dim
        };
        self.text(
            r.x + 5.0 + dx,
            self.line_top(r, 13.0),
            value,
            FontKind::Sans,
            13.0,
            fg,
        );
        if focused {
            let cx = r.x + 5.0 + w_before + dx;
            let cc = self.st.palette.text;
            self.ctx.set_source_rgb(cc.0, cc.1, cc.2);
            self.ctx.set_line_width(1.2);
            self.ctx.move_to(cx, r.y + 4.0);
            self.ctx.line_to(cx, r.bottom() - 4.0);
            let _ = self.ctx.stroke();
        }
        let _ = self.ctx.restore();
        outcome
    }

    /// Width a combo header needs to fit its longest option
    /// (text + left pad + dropdown-arrow zone), so the
    /// current value never clips.
    pub fn combo_fit_width(&self, options: &[String]) -> f64 {
        options
            .iter()
            .map(|o| self.measure(o, FontKind::Sans, 13.0))
            .fold(0.0f64, f64::max)
            + 28.0
    }

    /// Dropdown combo header. When open, registers an overlay
    /// list drawn later by `combo_overlay` (topmost layer);
    /// selection is reported by `combo_overlay` as (id, index).
    pub fn combo(&mut self, id: &str, r: Rect, current: &str, options: &[String]) {
        let _ = self.claim_press(id, r);
        let hovered = self.hovered(r);
        let is_open = self.st.open_combo.as_deref() == Some(id);
        self.fill_rrect(
            r,
            4.0,
            if hovered || is_open {
                self.st.palette.button_hover
            } else {
                self.st.palette.button
            },
        );
        self.stroke_rrect(
            r,
            4.0,
            if is_open {
                self.st.palette.accent
            } else if hovered {
                self.st.palette.border_strong
            } else {
                self.st.palette.border
            },
            1.0,
        );
        self.text(
            r.x + 6.0,
            self.line_top(r, 13.0),
            current,
            FontKind::Sans,
            13.0,
            self.st.palette.text,
        );
        // drawn dropdown arrow (the ▾ glyph is missing in some fonts)
        let ax = r.right() - 14.0;
        let ay = r.y + r.h / 2.0;
        self.ctx.set_source_rgb(
            self.st.palette.text_dim.0,
            self.st.palette.text_dim.1,
            self.st.palette.text_dim.2,
        );
        self.ctx.move_to(ax - 4.0, ay - 3.0);
        self.ctx.line_to(ax + 4.0, ay - 3.0);
        self.ctx.line_to(ax, ay + 3.0);
        self.ctx.close_path();
        let _ = self.ctx.fill();

        if self.released_inside(id, r) {
            self.st.active = None;
            self.st.open_combo = if is_open { None } else { Some(id.to_string()) };
        }
        if self.st.open_combo.as_deref() == Some(id) {
            self.st.combo_overlay =
                Some((id.to_string(), r, options.to_vec(), current.to_string()));
        }
    }

    /// Editable combo (Win32 parity: type a value or pick from
    /// the dropdown). The text portion behaves like a text field
    /// (Changed on every edit, Submitted on Enter, Cancelled on
    /// Esc); the arrow button toggles the dropdown overlay.
    pub fn combo_edit(
        &mut self,
        id: &str,
        r: Rect,
        value: &mut String,
        options: &[String],
    ) -> FieldOutcome {
        let arrow_w = 24.0;
        let field_r = Rect::new(r.x, r.y, r.w - arrow_w, r.h);
        let btn_r = Rect::new(r.right() - arrow_w, r.y, arrow_w, r.h);
        let is_open = self.st.open_combo.as_deref() == Some(id);
        let focused = self.st.focus.as_deref() == Some(id);
        // Combo chrome around field + button.
        let hovered = self.hovered(r);
        self.fill_rrect(
            r,
            4.0,
            if hovered || is_open {
                self.st.palette.button_hover
            } else {
                self.st.palette.button
            },
        );
        self.stroke_rrect(
            r,
            4.0,
            if focused || is_open {
                self.st.palette.accent
            } else if hovered {
                self.st.palette.border_strong
            } else {
                self.st.palette.border
            },
            if focused { 1.6 } else { 1.0 },
        );
        let outcome = self.text_field_impl(id, field_r, value, true, false);
        // Separator + arrow in the button zone.
        self.fill(
            Rect::new(btn_r.x, btn_r.y + 3.0, 1.0, btn_r.h - 6.0),
            self.st.palette.border,
        );
        let ax = btn_r.x + btn_r.w / 2.0;
        let ay = btn_r.y + btn_r.h / 2.0;
        self.ctx.set_source_rgb(
            self.st.palette.text_dim.0,
            self.st.palette.text_dim.1,
            self.st.palette.text_dim.2,
        );
        self.ctx.move_to(ax - 4.0, ay - 3.0);
        self.ctx.line_to(ax + 4.0, ay - 3.0);
        self.ctx.line_to(ax, ay + 3.0);
        self.ctx.close_path();
        let _ = self.ctx.fill();
        let arrow_id = format!("{id}_arrow");
        let _ = self.claim_press(&arrow_id, btn_r);
        if self.released_inside(&arrow_id, btn_r) {
            self.st.active = None;
            self.st.open_combo = if is_open { None } else { Some(id.to_string()) };
        }
        if self.st.open_combo.as_deref() == Some(id) {
            self.st.combo_overlay = Some((id.to_string(), r, options.to_vec(), value.clone()));
        }
        outcome
    }

    /// Draw the registered combo dropdown (call after dialogs).
    /// Returns (combo_id, chosen_index) on selection.
    pub fn combo_overlay(&mut self) -> Option<(String, usize)> {
        let (id, r, options, current) = self.st.combo_overlay.take()?;
        if self.st.open_combo.as_deref() != Some(id.as_str()) {
            return None;
        }
        let item_h = 23.0;
        let list_w = r.w.max(
            options
                .iter()
                .map(|o| self.measure(o, FontKind::Sans, 13.0))
                .fold(0.0f64, f64::max)
                + 24.0,
        );
        // Floating Breeze list: padded, rounded, shadowed panel
        // with rounded hover rows (pad 3px around the items).
        let list = Rect::new(
            r.x,
            r.bottom() + 2.0,
            list_w,
            item_h * options.len() as f64 + 6.0,
        );
        self.block_press(list);
        self.panel_shadow(list, 6.0);
        self.fill_rrect(list, 6.0, self.st.palette.surface);
        self.stroke_rrect(list, 6.0, self.st.palette.border, 1.0);
        let saved_priority = self.st.claim_priority;
        self.st.claim_priority = true;
        let mut chosen = None;
        for (i, opt) in options.iter().enumerate() {
            let ir = Rect::new(
                list.x + 3.0,
                list.y + 3.0 + i as f64 * item_h,
                list.w - 6.0,
                item_h - 2.0,
            );
            let hov = self.hovered(ir);
            if hov {
                self.fill_rrect(ir, 4.0, self.st.palette.sel_bg);
            }
            let fg = if hov {
                self.st.palette.on_accent
            } else {
                self.st.palette.text
            };
            if *opt == current {
                self.draw_check(ir.x + 8.0, ir.y + ir.h / 2.0, fg);
            }
            self.text(
                ir.x + 16.0,
                self.line_top(ir, 13.0),
                opt,
                FontKind::Sans,
                13.0,
                fg,
            );
            if self.claim_press(&format!("{id}#{i}"), ir) {
                chosen = Some(i);
            }
        }
        self.st.claim_priority = saved_priority;
        chosen.map(|i| {
            self.st.open_combo = None;
            self.st.active = None;
            (id, i)
        })
    }

    /// Menu bar titles across `x..x+w` at `y`. The dropdown itself
    /// is drawn later by `menu_dropdown` so it sits on top of the
    /// toolbar/editor (menus are drawn after everything else).
    pub fn menu_bar(&mut self, x: f64, y: f64, w: f64, menus: &[MenuDef]) -> Option<MenuHit> {
        let bar_h = 26.0;
        self.fill(Rect::new(x, y, w, bar_h), self.st.palette.window);
        self.hline(x, x + w, y + bar_h - 0.5, self.st.palette.border);
        let hit: Option<MenuHit> = None;
        let mut cx = x + 4.0;
        let open_title = self.st.open_menu.clone();
        for menu in menus {
            let tw = self.measure(menu.label, FontKind::Sans, 13.0) + 16.0;
            let r = Rect::new(cx, y, tw, bar_h);
            let is_open = open_title.as_deref() == Some(menu.label);
            let pill = Rect::new(r.x + 2.0, y + 3.0, tw - 4.0, bar_h - 6.0);
            if is_open {
                self.fill_rrect(pill, 5.0, self.st.palette.button_down);
            } else if self.hovered(r) {
                self.fill_rrect(pill, 5.0, self.st.palette.button_hover);
            }
            // hover-switch while a menu is open
            if open_title.is_some() && !is_open && self.hovered(r) {
                self.st.open_menu = Some(menu.label.to_string());
                self.st.open_submenu = None;
                self.st.menu_sel = None;
            }
            self.text(
                r.x + 8.0,
                self.line_top(r, 13.0),
                menu.label,
                FontKind::Sans,
                13.0,
                self.st.palette.text,
            );
            if let Some((px, py)) = self.st.press {
                if !self.st.press_claimed && !self.st.modal && r.contains(px, py) {
                    self.st.press_claimed = true;
                    self.st.open_menu = if is_open {
                        None
                    } else {
                        Some(menu.label.to_string())
                    };
                    self.st.open_submenu = None;
                }
            }
            cx += tw;
        }
        hit
    }

    /// Draw the currently open menu dropdown (call late in the
    /// frame, after editor/panels, before dialogs). `bar_bottom`
    /// is the y just below the menu bar; titles start at x=4.
    pub fn menu_dropdown(&mut self, menus: &[MenuDef], bar_bottom: f64) -> Option<MenuHit> {
        let open = self.st.open_menu.clone()?;
        let menu = menus.iter().find(|m| m.label == open)?;
        let mut tx = 4.0;
        for m in menus {
            if m.label == open {
                break;
            }
            tx += self.measure(m.label, FontKind::Sans, 13.0) + 16.0;
        }
        let saved = self.st.claim_priority;
        self.st.claim_priority = true;
        let hit = self.draw_menu_items(tx, bar_bottom, &menu.items, vec![menu.label.to_string()]);
        self.st.claim_priority = saved;
        if hit.is_some() {
            // A chosen item closes the menu. (The press is already
            // claimed by the item, so the "close on unclaimed press"
            // logic elsewhere never sees it.)
            self.st.open_menu = None;
            self.st.open_submenu = None;
            self.st.menu_sel = None;
        }
        hit
    }

    /// Register press-blocking rects for the open dropdown (and any
    /// open submenu) BEFORE the toolbar/editor draw. The dropdown
    /// itself is drawn later in the frame (on top), but without this
    /// pre-registration a press on a menu item overlapping the
    /// toolbar would be claimed by the toolbar button underneath
    /// first (clicking Statistics fired Save As).
    pub fn block_open_menu(&mut self, menus: &[MenuDef], bar_bottom: f64) {
        let Some(open) = self.st.open_menu.clone() else {
            return;
        };
        let Some(menu) = menus.iter().find(|m| m.label == open) else {
            return;
        };
        let mut tx = 4.0;
        for m in menus {
            if m.label == open {
                break;
            }
            tx += self.measure(m.label, FontKind::Sans, 13.0) + 16.0;
        }
        self.block_menu_level(tx, bar_bottom, &menu.items, vec![menu.label.to_string()]);
    }

    fn block_menu_level(&mut self, x: f64, y: f64, items: &[MenuItem], path: Vec<String>) {
        fn item_width(ui: &Ui, item: &MenuItem) -> f64 {
            match item {
                MenuItem::Separator => 120.0,
                MenuItem::Action {
                    label, shortcut, ..
                } => {
                    30.0 + ui.measure(label, FontKind::Sans, 13.0)
                        + if shortcut.is_empty() {
                            0.0
                        } else {
                            12.0 + ui.measure(shortcut, FontKind::Sans, 13.0)
                        }
                }
                MenuItem::Submenu { label, items } => {
                    let _ = items;
                    42.0 + ui.measure(label, FontKind::Sans, 13.0)
                }
            }
        }
        let width = items
            .iter()
            .map(|i| item_width(self, i))
            .fold(140.0f64, f64::max);
        let height: f64 = items
            .iter()
            .map(|i| {
                if matches!(i, MenuItem::Separator) {
                    9.0
                } else {
                    ITEM_H
                }
            })
            .sum();
        let pad = 4.0;
        let rect = Rect::new(x, y - 1.0, width + 2.0 * pad, height + 1.0 + 2.0 * pad);
        self.block_press(rect);
        let ix = x + pad;
        let iw = width;
        let mut iy = y - 1.0 + pad;
        for item in items {
            match item {
                MenuItem::Separator => iy += 9.0,
                MenuItem::Action { .. } => iy += ITEM_H,
                MenuItem::Submenu { label, items: sub } => {
                    let id = format!("{}/{}", path.join("/"), label);
                    if self.st.open_submenu.as_deref() == Some(id.as_str()) {
                        let mut p = path.clone();
                        p.push(label.clone());
                        self.block_menu_level(ix + iw, iy - 3.0, sub, p);
                    }
                    iy += ITEM_H;
                }
            }
        }
    }

    fn draw_menu_items(
        &mut self,
        x: f64,
        y: f64,
        items: &[MenuItem],
        path: Vec<String>,
    ) -> Option<MenuHit> {
        fn item_width(ui: &Ui, item: &MenuItem) -> f64 {
            match item {
                MenuItem::Separator => 120.0,
                MenuItem::Action {
                    label, shortcut, ..
                } => {
                    30.0 + ui.measure(label, FontKind::Sans, 13.0)
                        + if shortcut.is_empty() {
                            0.0
                        } else {
                            12.0 + ui.measure(shortcut, FontKind::Sans, 13.0)
                        }
                }
                MenuItem::Submenu { label, items } => {
                    let _ = items;
                    42.0 + ui.measure(label, FontKind::Sans, 13.0)
                }
            }
        }
        let width = items
            .iter()
            .map(|i| item_width(self, i))
            .fold(140.0f64, f64::max);
        let height: f64 = items
            .iter()
            .map(|i| {
                if matches!(i, MenuItem::Separator) {
                    9.0
                } else {
                    ITEM_H
                }
            })
            .sum();
        // Start 1px above `y` so the top edge sits on (and
        // covers) the menu-bar underline: a single normal
        // top line instead of a doubled one.
        // Padded floating panel (Breeze menu): 4px insets,
        // rows highlight as rounded pills. Top still starts
        // 1px above `y` so the menu-bar underline reads as
        // one line.
        let pad = 4.0;
        let rect = Rect::new(x, y - 1.0, width + 2.0 * pad, height + 1.0 + 2.0 * pad);
        self.block_press(rect);
        self.panel_shadow(rect, 6.0);
        self.fill_rrect(rect, 6.0, self.st.palette.surface);
        self.stroke_rrect(rect, 6.0, self.st.palette.border, 1.0);
        let ix = x + pad;
        let iw = width;
        // Submenu ids opened from this level start with this
        // prefix; hovering a plain item/separator here closes
        // them (otherwise the submenu and its highlight stick
        // when the pointer moves on to another item).
        let level_prefix = format!("{}/", path.join("/"));

        // Pointer over a plain action/separator row at this
        // level closes this level's open submenu *before* the
        // loop draws it (clearing in-loop would leave a
        // one-frame ghost, and hover alone may not schedule
        // another redraw).
        {
            let mut ry = y - 1.0 + pad;
            for item in items {
                let rh = if matches!(item, MenuItem::Separator) {
                    9.0
                } else {
                    ITEM_H
                };
                if !matches!(item, MenuItem::Submenu { .. })
                    && Rect::new(ix, ry, iw, rh).contains(self.st.pointer.0, self.st.pointer.1)
                {
                    let stale = self
                        .st
                        .open_submenu
                        .as_deref()
                        .is_some_and(|s| s.starts_with(&level_prefix));
                    if stale {
                        self.st.open_submenu = None;
                    }
                    break;
                }
                ry += rh;
            }
        }

        let mut hit = None;
        let mut iy = y - 1.0 + pad;
        let mut idx = 0usize;
        for item in items {
            // Keyboard highlight applies to the active level (top
            // menu or the currently open submenu).
            let level = path.join("/");
            let kbd = (path.len() == 1
                && self.st.open_submenu.is_none()
                && self.st.menu_sel == Some(idx))
                || (path.len() > 1
                    && self.st.submenu_kbd
                    && self.st.open_submenu.as_deref() == Some(level.as_str())
                    && self.st.submenu_sel == Some(idx));
            idx += 1;
            match item {
                MenuItem::Separator => {
                    self.hline(ix + 8.0, ix + iw - 8.0, iy + 4.5, self.st.palette.border);
                    iy += 9.0;
                }
                MenuItem::Action {
                    label,
                    shortcut,
                    enabled,
                    check,
                } => {
                    let r = Rect::new(ix, iy, iw, ITEM_H);
                    let hov = *enabled && (self.hovered(r) || kbd);
                    if hov {
                        self.fill_rrect(
                            Rect::new(r.x, r.y + 1.0, r.w, r.h - 2.0),
                            4.0,
                            self.st.palette.sel_bg,
                        );
                    }
                    let fg = if !enabled {
                        self.st.palette.text_dim
                    } else if hov {
                        self.st.palette.on_accent
                    } else {
                        self.st.palette.text
                    };
                    if let Some(on) = check {
                        if *on {
                            self.draw_check(ix + 12.0, iy + ITEM_H / 2.0, fg);
                        }
                    }
                    self.text(
                        ix + 24.0,
                        self.line_top(Rect::new(ix, iy, iw, ITEM_H), 13.0),
                        label,
                        FontKind::Sans,
                        13.0,
                        fg,
                    );
                    if !shortcut.is_empty() {
                        let sw = self.measure(shortcut, FontKind::Sans, 13.0);
                        self.text(
                            ix + iw - sw - 10.0,
                            self.line_top(Rect::new(ix, iy, iw, ITEM_H), 13.0),
                            shortcut,
                            FontKind::Sans,
                            13.0,
                            fg,
                        );
                    }
                    if *enabled && !self.st.press_claimed {
                        if let Some((px, py)) = self.st.press {
                            if r.contains(px, py) {
                                self.st.press_claimed = true;
                                self.st.active = None;
                                let mut p = path.clone();
                                p.push(label.clone());
                                hit = Some(MenuHit { path: p });
                            }
                        }
                    }
                    iy += ITEM_H;
                }
                MenuItem::Submenu { label, items: sub } => {
                    let r = Rect::new(ix, iy, iw, ITEM_H);
                    let id = format!("{}/{}", path.join("/"), label);
                    let hov = self.hovered(r) || kbd;
                    if hov && self.st.open_submenu.as_deref() != Some(id.as_str()) {
                        self.st.open_submenu = Some(id.clone());
                    }
                    if self.st.open_submenu.as_deref() == Some(id.as_str()) {
                        self.fill_rrect(
                            Rect::new(r.x, r.y + 1.0, r.w, r.h - 2.0),
                            4.0,
                            self.st.palette.sel_bg,
                        );
                    }
                    let fg = if self.st.open_submenu.as_deref() == Some(id.as_str()) {
                        self.st.palette.on_accent
                    } else {
                        self.st.palette.text
                    };
                    self.text(
                        ix + 24.0,
                        self.line_top(Rect::new(ix, iy, iw, ITEM_H), 13.0),
                        label,
                        FontKind::Sans,
                        13.0,
                        fg,
                    );
                    // submenu arrow (drawn; ▶ may be missing in some fonts)
                    let tip_x = ix + iw + pad - 12.0;
                    let ay = iy + ITEM_H / 2.0 + 0.5;
                    self.ctx.set_source_rgb(fg.0, fg.1, fg.2);
                    self.ctx.move_to(tip_x - 7.0, ay - 4.5);
                    self.ctx.line_to(tip_x - 7.0, ay + 4.5);
                    self.ctx.line_to(tip_x, ay);
                    self.ctx.close_path();
                    let _ = self.ctx.fill();
                    if self.st.open_submenu.as_deref() == Some(id.as_str()) {
                        let mut p = path.clone();
                        p.push(label.clone());
                        if let Some(h) = self.draw_menu_items(ix + iw, iy - 3.0, sub, p) {
                            hit = Some(h);
                        }
                    }
                    iy += ITEM_H;
                }
            }
        }
        hit
    }

    /// Remove and report the first queued key with this keysym
    /// (used by dialogs for Escape/Return defaults).
    pub fn take_key(&mut self, sym: u32) -> bool {
        if let Some(pos) = self.st.keys.iter().position(|k| k.sym == sym) {
            self.st.keys.remove(pos);
            true
        } else {
            false
        }
    }

    fn draw_check(&self, cx: f64, cy: f64, rgb: Rgb) {
        self.ctx.set_source_rgb(rgb.0, rgb.1, rgb.2);
        self.ctx.set_line_width(1.6);
        self.ctx.move_to(cx - 4.0, cy + 0.5);
        self.ctx.line_to(cx - 1.0, cy + 3.5);
        self.ctx.line_to(cx + 4.5, cy - 3.5);
        let _ = self.ctx.stroke();
    }

    /// HxD compare-result icon: blue circle with a white check
    /// (match) or red circle with a white cross (mismatch).
    pub fn draw_check_icon(&self, cx: f64, cy: f64, r: f64, ok: bool) {
        let (cr, cg, cb) = if ok {
            (0.0, 0.47, 0.84)
        } else {
            (0.85, 0.2, 0.2)
        };
        self.ctx.set_source_rgb(cr, cg, cb);
        self.ctx.arc(cx, cy, r, 0.0, std::f64::consts::TAU);
        let _ = self.ctx.fill();
        self.ctx.set_source_rgb(1.0, 1.0, 1.0);
        self.ctx.set_line_width(1.6);
        if ok {
            self.ctx.move_to(cx - r * 0.45, cy + r * 0.08);
            self.ctx.line_to(cx - r * 0.16, cy + r * 0.42);
            self.ctx.line_to(cx + r * 0.45, cy - r * 0.38);
        } else {
            self.ctx.move_to(cx - r * 0.4, cy - r * 0.4);
            self.ctx.line_to(cx + r * 0.4, cy + r * 0.4);
            self.ctx.move_to(cx + r * 0.4, cy - r * 0.4);
            self.ctx.line_to(cx - r * 0.4, cy + r * 0.4);
        }
        let _ = self.ctx.stroke();
    }

    pub fn close_menus(&mut self) {
        self.st.open_menu = None;
        self.st.open_submenu = None;
    }

    pub fn close_combo(&mut self) {
        self.st.open_combo = None;
    }

    /// Horizontal splitter: while dragged, returns Some(pointer_y).
    pub fn h_splitter(&mut self, id: &str, r: Rect) -> Option<f64> {
        self.claim_press(id, r);
        if self.st.active.as_deref() == Some(id) {
            if self.st.release.is_some() {
                self.st.active = None;
                return None;
            }
            return Some(self.st.pointer.1);
        }
        None
    }

    /// Vertical splitter: while dragged, returns Some(pointer_x).
    pub fn v_splitter(&mut self, id: &str, r: Rect) -> Option<f64> {
        self.claim_press(id, r);
        if self.st.active.as_deref() == Some(id) {
            if self.st.release.is_some() {
                self.st.active = None;
                return None;
            }
            return Some(self.st.pointer.0);
        }
        None
    }

    /// Modal dialog: dims the whole window, draws a centered panel
    /// with title bar + close button. Returns (content_rect, closed).
    /// Presses are blocked for the editor while open (block rects).
    pub fn dialog(&mut self, win: Rect, title: &str, w: f64, h: f64) -> (Rect, bool) {
        self.st.claim_priority = true;
        self.block_press(win);
        self.fill_rgba(win, (0.0, 0.0, 0.0, 0.25));
        let panel = Rect::new(
            win.x + ((win.w - w) / 2.0).max(0.0),
            win.y + ((win.h - h) / 2.0).max(0.0),
            w.min(win.w),
            h.min(win.h),
        );
        // Breeze dialog: shadowed rounded panel on the window
        // background, borderless title row (bold title + ghost
        // close), no header strip or rule line.
        self.panel_shadow(panel, 8.0);
        self.fill_rrect(panel, 8.0, self.st.palette.window);
        self.stroke_rrect(panel, 8.0, self.st.palette.border, 1.0);
        let title_h = 28.0;
        self.text(
            panel.x + 12.0,
            self.line_top(Rect::new(panel.x, panel.y, panel.w, title_h), 13.0),
            title,
            FontKind::SansBold,
            13.0,
            self.st.palette.text,
        );
        let close_r = Rect::new(panel.right() - 30.0, panel.y + 3.0, 24.0, 22.0);
        let closed = self.button("__dialog_close", close_r, "×", true);
        (panel.inset(12.0).with_top(panel.y + title_h + 10.0), closed)
    }
}

impl Rect {
    fn with_top(&self, top: f64) -> Rect {
        Rect::new(self.x, top, self.w, (self.bottom() - top).max(0.0))
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut i = idx - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Largest char boundary `<= idx` (clamped to the string's length).
fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// xkbcommon keysym codes used by dialogs (values from keysyms.h).
pub mod keys {
    pub const ESCAPE: u32 = 0xff1b;
    pub const RETURN: u32 = 0xff0d;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run one full frame: begin, draw through `f`, end.
    fn frame(st: &mut UiState, mut f: impl FnMut(&mut Ui)) {
        let surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 200, 100).unwrap();
        let ctx = cairo::Context::new(&surf).unwrap();
        let mut ui = Ui::new(&ctx, st);
        ui.begin_frame();
        f(&mut ui);
        ui.end_frame();
    }

    #[test]
    fn a_release_over_a_button_does_not_fire_without_a_press_on_it() {
        let mut st = UiState::new();
        let r = Rect::new(10.0, 10.0, 80.0, 26.0);
        // Press on the button, release outside.
        st.on_press(20.0, 20.0);
        frame(&mut st, |ui| {
            ui.button("b", r, "B", true);
        });
        st.on_release(150.0, 90.0);
        frame(&mut st, |ui| {
            ui.button("b", r, "B", true);
        });
        // A press elsewhere, then a release over the button: the old
        // press gesture is over, so this must not count as a click.
        st.on_press(150.0, 90.0);
        frame(&mut st, |ui| {
            ui.button("b", r, "B", true);
        });
        st.on_release(20.0, 20.0);
        let mut fired = false;
        frame(&mut st, |ui| fired |= ui.button("b", r, "B", true));
        assert!(!fired, "release over a button without a press on it");
        // A real click still fires.
        st.on_press(20.0, 20.0);
        frame(&mut st, |ui| {
            ui.button("b", r, "B", true);
        });
        st.on_release(20.0, 20.0);
        frame(&mut st, |ui| fired |= ui.button("b", r, "B", true));
        assert!(fired, "a press+release on the button fires");
    }

    #[test]
    fn a_field_cursor_is_clamped_to_char_boundaries() {
        // A caller may pass a cursor in the wrong unit (`focus_field`
        // takes bytes) or rewrite the value under it: slicing must
        // still land on a boundary instead of panicking.
        let mut st = UiState::new();
        st.focus_field("f", 2, false); // inside the 'é' (bytes 1..3)
        let mut value = "aé".to_string();
        frame(&mut st, |ui| {
            ui.text_field("f", Rect::new(0.0, 0.0, 120.0, 24.0), &mut value, true);
        });
        assert_eq!(st.fields.get("f").unwrap().cursor, 1);
    }
}
