//! Waypad -- a fast and small text editor for Wayland.
//!
//! Frontend split: this file owns the Wayland connection and window
//! plumbing, `app.rs` the editor model and drawing, `editor.rs` the
//! text view, and `ui.rs` a re-export shim over the shared
//! `waygui` crate (sibling repo ../waygui).

mod app;
mod editor;
mod lsp_client;
mod session_mgmt;
mod syntax;
mod ui;

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use wayland_client::{
    delegate_noop,
    protocol::wl_data_device_manager::DndAction,
    protocol::{
        wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
        wl_data_source, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::Shape as CursorShapeEnum,
    wp_cursor_shape_device_v1::WpCursorShapeDeviceV1,
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1,
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use xkbcommon::xkb::{
    self, Context, KeyDirection, Keymap, State, STATE_MODS_DEPRESSED, STATE_MODS_LATCHED,
    STATE_MODS_LOCKED,
};

use app::{CtxMenu, Dialog, FindState, Pane, SplitterHit};
use session_mgmt::client::{xdg_session_manager_v1, xdg_session_v1, xdg_toplevel_session_v1};
use ui::{CursorKind, UiState};
use waypad_core::{Paths, Pos, Store};

// ---------------------------------------------------------------- SHM pool

struct PoolData {
    /// Both buffers, mapped: frames are drawn straight into the
    /// shared memory (no per-frame surface clear or row copies).
    map: *mut u8,
    map_len: usize,
    pool: wl_shm_pool::WlShmPool,
    buffers: [wl_buffer::WlBuffer; 2],
    busy: [bool; 2],
    w: u32,
    h: u32,
    gen: usize,
}

impl Drop for PoolData {
    fn drop(&mut self) {
        // The cairo surfaces over this mapping are short-lived
        // locals, so nothing references it by the time the pool goes.
        unsafe {
            libc::munmap(self.map as *mut libc::c_void, self.map_len);
        }
    }
}

struct Kbd {
    state: State,
    /// Kept so a focus loss can rebuild `state` (held keys now belong
    /// to another surface: their releases will never arrive here).
    keymap: Keymap,
    ctrl_mask: u32,
    shift_mask: u32,
    alt_mask: u32,
}

struct CursorDevice {
    pointer: wl_pointer::WlPointer,
    device: WpCursorShapeDeviceV1,
    enter_serial: u32,
    shape: Option<CursorShape>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)]
enum CursorShape {
    Arrow,
    Text,
    Pointer,
    EwResize,
    NsResize,
    NwseResize,
    NeswResize,
}

/// Resize cursor for the CSD frame bands (the same 8px window
/// edges `draw_titlebar` acts on). None in the interior, and when
/// maximized: a maximized window cannot be edge-resized.
fn csd_edge_shape(x: f64, y: f64, w: f64, h: f64, maximized: bool) -> Option<CursorShape> {
    if maximized || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let e = 8.0;
    let (l, r, t, b) = (x < e, x > w - e, y < e, y > h - e);
    match (l, r, t, b) {
        (true, _, true, _) => Some(CursorShape::NwseResize),
        (_, true, true, _) => Some(CursorShape::NeswResize),
        (true, _, _, true) => Some(CursorShape::NeswResize),
        (_, true, _, true) => Some(CursorShape::NwseResize),
        (true, _, _, _) | (_, true, _, _) => Some(CursorShape::EwResize),
        (_, _, true, _) | (_, _, _, true) => Some(CursorShape::NsResize),
        _ => None,
    }
}

/// Client-side key repeat (Wayland compositors do not repeat keys).
#[derive(Clone)]
pub struct KeyRepeat {
    /// Evdev key code that armed this repeat: a release is matched by
    /// code, not keysym (the keysym changes if a modifier is pressed
    /// while the key is held, which used to leave it repeating).
    pub key: u32,
    pub sym: u32,
    pub utf8: String,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub next: Instant,
    pub interval: Duration,
}

pub struct App {
    pub running: bool,
    pub quitting: bool,
    // wayland objects
    compositor: Option<wl_compositor::WlCompositor>,
    shm: Option<wl_shm::WlShm>,
    wm_base: Option<xdg_wm_base::XdgWmBase>,
    surface: Option<wl_surface::WlSurface>,
    xdg_surface: Option<xdg_surface::XdgSurface>,
    toplevel: Option<xdg_toplevel::XdgToplevel>,
    decoration_manager: Option<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1>,
    toplevel_decoration: Option<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<Kbd>,
    keyboard_proxy: Option<wl_keyboard::WlKeyboard>,
    pointer_proxy: Option<wl_pointer::WlPointer>,
    data_manager: Option<wl_data_device_manager::WlDataDeviceManager>,
    data_device: Option<wl_data_device::WlDataDevice>,
    data_source: Option<wl_data_source::WlDataSource>,
    clipboard_text: String,
    own_clipboard: bool,
    data_offer: Option<(wl_data_offer::WlDataOffer, Vec<String>, bool)>,
    pending_offer: Option<(wl_data_offer::WlDataOffer, Vec<String>)>,
    /// Source actions advertised for the pending / active drag offer.
    pending_source_actions: Option<wl_data_device_manager::DndAction>,
    /// Set when a persistent window's state is discarded on close so
    /// main removes its compositor-side session before exiting.
    pub discard_compositor_session: bool,
    expect_own_offer: bool,
    serial: u32,
    // cursor
    cursor_shape_manager: Option<WpCursorShapeManagerV1>,
    cursor_devices: Vec<CursorDevice>,
    cursor_theme: Option<wayland_cursor::CursorTheme>,
    cursor_surface: Option<wl_surface::WlSurface>,
    cursor_shape: Option<CursorShape>,
    last_enter_serial: u32,
    // window
    pub scale: i32,
    applied_scale: i32,
    /// Scale factor per wl_output (keyed by protocol id) and the
    /// outputs this surface is currently on: the window's scale is the
    /// max over the entered ones, so mixed-DPI setups and moving the
    /// window between outputs do the right thing.
    output_scales: std::collections::HashMap<u32, i32>,
    entered_outputs: std::collections::HashSet<u32>,
    pub size: (u32, u32),
    pub configured: bool,
    pool: Option<PoolData>,
    next_pool_gen: usize,
    pub pending_redraw: bool,
    pub dirty: bool,
    last_title: String,
    maximize_pending: bool,
    toplevel_maximized: bool,
    // xdg-session-management (optional global: KWin today). Lets the
    // compositor restore the window's position/size/workspace.
    session_manager: Option<xdg_session_manager_v1::XdgSessionManagerV1>,
    session: Option<xdg_session_v1::XdgSessionV1>,
    toplevel_session: Option<xdg_toplevel_session_v1::XdgToplevelSessionV1>,
    /// True when this instance owns the persisted session id (holds the
    /// session flock); a second concurrent instance runs ephemeral.
    session_adopt: bool,
    /// Compositor-issued session id, persisted in session.json.
    pub session_id: Option<String>,
    // ui + app model (defined in app.rs)
    pub ui: UiState,
    pub panes: Vec<Pane>,
    pub layout: waypad_core::LayoutNode,
    pub active_pane: usize,
    /// Folder tree sidebar (Sublime-style "open folder").
    pub sidebar: Option<app::Sidebar>,
    /// Last drawn sidebar rect (for edge hit-testing/cursor).
    pub sidebar_rect: Option<crate::ui::Rect>,
    /// Right-edge drag in progress (resizes `sidebar.width`).
    pub sidebar_dragging: bool,
    pub settings: waypad_core::EditorSettings,
    pub untitled_counter: usize,
    pub splitters: Vec<SplitterHit>,
    pub dragging_split: Option<Vec<usize>>,
    pub find: FindState,
    pub dialog: Option<Dialog>,
    pub status_msg: Option<String>,
    pub store: Store,
    /// Every tab's document, by handle. Tabs hold a `DocId` into
    /// this store (the single owner), so two views can share one
    /// document; a document is freed when its last tab releases it.
    pub docs: waypad_core::DocumentStore,
    pub session_dirty: bool,
    pub backup_due: bool,
    pub last_autosave: Instant,
    pub left_down: bool,
    pub last_click: Option<(Instant, f64, f64)>,
    pub blink_visible: bool,
    pub blink_last: Instant,
    /// Keyboard activation (xdg-toplevel "activated" state). The
    /// caret blinks only while the window is active, so an unfocused
    /// or minimized window sleeps instead of repainting twice a second.
    pub activated: bool,
    /// The pending frame only toggles the caret: repaint just the
    /// caret band(s) instead of the whole window.
    pub blink_only: bool,
    /// Buffer currently attached to the surface (last presented).
    /// Blink repaints go to the *other* buffer: the attached one is
    /// never released by the compositor while it is on screen, so it
    /// cannot be modified in place.
    front_idx: Option<usize>,
    /// Per buffer: outside the caret band, the pixels match the
    /// latest full frame. A full frame validates only its own buffer;
    /// the first blink after it copies the front buffer into the
    /// spare one (once), after which blinks ping-pong band-only.
    buf_valid: [bool; 2],
    /// Caret-band pixels (device space) of the last full frame with the
    /// caret hidden: a blink restores them and repaints the caret
    /// instead of redrawing the window.
    caret_snap: Option<(crate::ui::Rect, Vec<u8>)>,
    pub repeat: Option<KeyRepeat>,
    // editor/app state shared with app.rs
    pub normal_size: (u32, u32),
    pub shift_down: bool,
    pub ctrl_down: bool,
    pub press_double: bool,
    pub selecting: Option<(usize, usize)>,
    pub pending_ensure: bool,
    pub conn_stored: Option<Connection>,
    pub qh_stored: Option<QueueHandle<App>>,
    /// First key of a pending chord (Ctrl+K ...).
    pub chord: Option<u32>,
    pub alt_down: bool,
    pub middle_down: bool,
    /// Active column selection: (anchor, current).
    pub column_drag: Option<(Pos, Pos)>,
    /// Draw our own titlebar (compositor has no server-side decorations).
    pub csd_active: bool,
    /// Dragging a tab: (pane, current tab index, press x).
    pub tab_drag: Option<(usize, usize, f64)>,
    /// Held for the process lifetime: the session-state flock.
    pub session_lock: Option<File>,
    /// False when another instance owns the state (or --no-session).
    pub persist_enabled: bool,
    /// Slot id when this process shows an extra window restored from
    /// `windows/<id>.json` (`--window <id>`); `None` for the primary
    /// window (which persists to `session.json`) and for ephemeral
    /// per-instance windows.
    pub window_id: Option<String>,
    /// Slot file adopted as this (primary) window because
    /// `session.json` was missing; removed once the adopted state is
    /// safely saved as the primary session.
    pub adopted_slot: Option<String>,
    /// True once Exit (Ctrl+Q / menu / SIGTERM from a sibling) asked
    /// every window to save and close.
    pub quit_all: bool,
    /// True when this window was closed individually (Close Window,
    /// titlebar ×, compositor close) rather than via Exit-all: its
    /// saved state (session/slot + its backups) is discarded on
    /// shutdown so the next launch does not restore it.
    pub close_discards_state: bool,
    /// A "Save & Close Window" is walking untitled dirty tabs
    /// through Save-As pickers; each completion resumes the close.
    pub pending_close_window_save: bool,
    /// Extra-window slot ids a launching primary must spawn as
    /// `--window <id>` child processes (drained by `main`).
    pub pending_window_spawns: Vec<String>,
    /// Pids of `--window` children spawned by this process; only
    /// these are reaped in `tick` (never `waitpid(-1)`, which would
    /// steal LSP server statuses).
    pub slot_children: Vec<u32>,
    /// Scrollbar drag: (pane, tab, grab offset inside the thumb).
    pub sb_drag: Option<(usize, usize, bool, f64)>,
    /// Right-click menu over the editor.
    pub ctx_menu: Option<CtxMenu>,
    /// Recently opened/saved paths, newest first.
    pub recent_files: Vec<String>,
    /// Closed tabs, newest last (Ctrl+Shift+T brings them back).
    pub closed_tabs: Vec<app::Tab>,
    /// Cap of the reopen history.
    pub closed_cap: usize,
    /// Drag-and-drop file offer (text/uri-list).
    drop_offer: Option<wl_data_offer::WlDataOffer>,
    drop_mimes: Vec<String>,
    drop_source_actions: Option<wl_data_device_manager::DndAction>,
    drop_action: Option<wl_data_device_manager::DndAction>,
    /// Find-bar hits of the active tab (cache key: tab id, doc
    /// revision, query, match case, whole word).
    pub find_matches: Vec<(Pos, Pos)>,
    pub find_cache_key: Option<(String, u64, String, bool, bool)>,
    /// LSP hub: external language servers for the open buffers
    /// (diagnostics, hover, go-to-definition). Inert when every
    /// buffer's language has no installed server.
    pub lsp: crate::lsp_client::LspHub,
    /// Hover popup on screen: (text, anchor x, anchor y, expiry).
    pub lsp_hover: Option<(String, f64, f64, Instant)>,
    /// Pointer dwell tracking for hover: (x, y, since).
    pub lsp_dwell: Option<(f64, f64, Instant)>,
    /// (uri, pos) the last hover request was made for.
    pub lsp_dwell_pos: Option<(String, Pos)>,
}

// ---------------------------------------------------------------- timers

/// Set by the SIGTERM/SIGINT handler (installed in `main`): the main
/// loop notices within one tick and runs the normal exit-all path
/// (save state, close), instead of dying mid-write.
static QUIT_SIGNAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn handle_quit_signal(_sig: i32) {
    QUIT_SIGNAL.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Damage a surface region: `damage_buffer` is wl_surface v4+, older
/// compositors only know `damage` in surface coordinates (the buffer
/// is scaled by `scale`).
fn damage(surface: &wl_surface::WlSurface, scale: u32, x: i32, y: i32, w: i32, h: i32) {
    if surface.version() >= 4 {
        surface.damage_buffer(x, y, w, h);
    } else {
        let s = scale.max(1) as i32;
        surface.damage(
            x / s,
            y / s,
            ((w + s - 1) / s).max(1),
            ((h + s - 1) / s).max(1),
        );
    }
}

impl App {
    /// Window scale from the outputs this surface is on (the max),
    /// falling back to 1 when none reports one.
    fn recompute_scale(&mut self) {
        let s = self
            .entered_outputs
            .iter()
            .filter_map(|id| self.output_scales.get(id))
            .copied()
            .max()
            .unwrap_or(1)
            .max(1);
        if s != self.scale {
            self.scale = s;
            self.mark_dirty();
        }
    }

    /// Milliseconds until the next timed action (blink, repeat,
    /// autosave) or -1 when nothing is pending.
    pub fn next_timeout_ms(&self) -> i32 {
        let mut t: i64 = 1_000_000;
        if self.activated && self.ui.focus.is_none() && self.dialog.is_none() {
            let elapsed = self.blink_last.elapsed().as_millis() as i64;
            t = t.min((530 - elapsed).clamp(0, 530));
        }
        if let Some(r) = &self.repeat {
            let elapsed = r.next.saturating_duration_since(Instant::now()).as_millis() as i64;
            t = t.min(elapsed.max(0));
        }
        if self.backup_due || self.session_dirty {
            let elapsed = self.last_autosave.elapsed().as_millis() as i64;
            t = t.min((250 - elapsed).clamp(0, 250));
        }
        if let Some(d) = self.lsp.next_due() {
            t = t.min(d.as_millis() as i64);
        }
        if t >= 1_000_000 {
            -1
        } else {
            t as i32
        }
    }

    /// Run due timer work: caret blink toggle, key repeat, autosave.
    pub fn tick(&mut self, conn: &Connection, qh: &QueueHandle<Self>) {
        // Reap only our own `--window` children so crashed slots do
        // not linger as zombies, without stealing LSP child statuses.
        self.slot_children.retain(|&pid| {
            let mut status = 0i32;
            let r = unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) };
            r == 0
        });
        // A sibling's Exit (or `kill`, a desktop shutdown) lands here
        // as SIGTERM: save and close just like a local Ctrl+Q.
        if QUIT_SIGNAL.swap(false, std::sync::atomic::Ordering::SeqCst) && !self.quit_all {
            self.request_quit();
        }
        if self.activated
            && self.ui.focus.is_none()
            && self.dialog.is_none()
            && self.blink_last.elapsed() >= Duration::from_millis(530)
        {
            self.blink_visible = !self.blink_visible;
            self.blink_last = Instant::now();
            // Only ask for a band-only patch when nothing else is
            // waiting to be painted: a full repaint triggered by an
            // event in this same batch must not be swallowed by a
            // blink patch (the event's change would never be drawn).
            if !self.dirty {
                self.dirty = true;
                self.blink_only = true;
            }
        }
        let mut fired = false;
        if let Some(r) = &mut self.repeat {
            let now = Instant::now();
            // After a long stall (suspend, slow save, blocking read),
            // don't emit a burst of synthetic keys that were never
            // held: at most one repeat per tick to catch up.
            if r.next + Duration::from_millis(150) < now {
                r.next = now;
            }
            let mut n = 0;
            while r.next <= now && n < 8 {
                r.next += r.interval;
                n += 1;
            }
            if n > 0 {
                fired = true;
            }
        }
        if fired {
            if let Some(r) = self.repeat.clone() {
                // Synthetic repeat: same path as a real key press,
                // including text fields.
                let (sym, utf8, ctrl, shift, alt) = (r.sym, r.utf8.clone(), r.ctrl, r.shift, r.alt);
                if self.ui.focus.is_some() || self.dialog_field_focused() {
                    self.ui.push_key(ui::KeyEv {
                        sym,
                        ctrl,
                        shift,
                        utf8,
                    });
                } else {
                    self.on_key(qh, conn, sym, ctrl, shift, alt, &utf8);
                }
                self.mark_dirty();
            }
        }
        if (self.backup_due || self.session_dirty)
            && self.last_autosave.elapsed() >= Duration::from_millis(250)
        {
            self.autosave();
        }
        // Language servers: sync buffers, collect responses. The
        // reader threads wake the loop through a pipe (see
        // `dispatch_timed`), so this costs nothing while idle.
        self.lsp_tick();
    }

    /// Mark the frame dirty for a full repaint.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
        self.blink_only = false;
    }

    pub fn reset_blink(&mut self) {
        self.blink_visible = true;
        self.blink_last = Instant::now();
    }
}

// ---------------------------------------------------------------- window

impl App {
    fn init_xdg_surface(&mut self, qh: &QueueHandle<Self>) {
        let Some(wm_base) = self.wm_base.as_ref() else {
            return;
        };
        let Some(surface) = self.surface.clone() else {
            return;
        };
        let xs = wm_base.get_xdg_surface(&surface, qh, ());
        let tl = xs.get_toplevel(qh, ());
        tl.set_app_id("waypad".to_string());
        tl.set_title("Waypad".to_string());
        if let Some(dm) = self.decoration_manager.as_ref() {
            let dec = dm.get_toplevel_decoration(&tl, qh, ());
            dec.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
            self.toplevel_decoration = Some(dec);
        }
        // Must run before the first commit: restore_toplevel is only
        // valid pre-map (a protocol error afterwards).
        self.init_session(qh, &tl);
        surface.commit();
        self.xdg_surface = Some(xs);
        self.toplevel = Some(tl);
    }

    /// May this window adopt a compositor session id (pass its saved
    /// id to `get_session` and persist a newly issued one)? The
    /// primary window (session flock holder) and each slot window
    /// (with its own slot-persisted id) may; an ephemeral second CLI
    /// instance may not - its session snapshot merely copies the
    /// primary's id, and passing an in-use id is a protocol error.
    fn may_adopt_session(&self) -> bool {
        self.persist_enabled && (self.session_lock.is_some() || self.window_id.is_some())
    }

    /// xdg-session-management: restore (or start tracking) this
    /// window's compositor-side session state. No-op without the
    /// global (sway/wlroots). Each adopting window passes only its
    /// own saved id, so several restored windows coexist.
    fn init_session(&mut self, qh: &QueueHandle<Self>, tl: &xdg_toplevel::XdgToplevel) {
        let Some(mgr) = self.session_manager.clone() else {
            return;
        };
        // Only windows whose state we persist adopt the compositor
        // session protocol; an ephemeral instance/slot must not create
        // an untracked persistent session it would never clean up.
        self.session_adopt = self.may_adopt_session();
        if !self.session_adopt {
            return;
        }
        let saved = self.session_id.clone().filter(|s| !s.is_empty());
        let session = mgr.get_session(
            xdg_session_manager_v1::Reason::Launch,
            saved.clone(),
            qh,
            (),
        );
        let ts = if saved.is_some() {
            session.restore_toplevel(tl, "main".to_string(), qh, ())
        } else {
            session.add_toplevel(tl, "main".to_string(), qh, ())
        };
        self.session = Some(session);
        self.toplevel_session = Some(ts);
    }

    /// Deferred from the registry handler: run after a full dispatch
    /// batch so every global it advertised (incl. the session manager)
    /// is bound before the toplevel commits for the first time.
    fn maybe_init_xdg_surface(&mut self, qh: &QueueHandle<Self>) {
        if self.xdg_surface.is_some() || self.surface.is_none() || self.wm_base.is_none() {
            return;
        }
        self.init_xdg_surface(qh);
    }

    pub fn set_title(&mut self, title: &str) {
        if self.last_title == title {
            return;
        }
        self.last_title = title.to_string();
        if let Some(tl) = self.toplevel.as_ref() {
            tl.set_title(title.to_string());
        }
    }

    pub fn toggle_maximized(&mut self) {
        if let Some(tl) = self.toplevel.as_ref() {
            if self.toplevel_maximized {
                tl.unset_maximized();
            } else {
                tl.set_maximized();
            }
        }
    }

    // ---- redraw / pool ----

    /// Returns true if a frame was drawn+presented. False means both
    /// buffers are busy (or setup incomplete): the caller must
    /// dispatch events instead of spinning.
    fn redraw(&mut self, qh: &QueueHandle<Self>) -> bool {
        if !self.configured || self.surface.is_none() || self.shm.is_none() {
            return false;
        }
        let scale = self.scale.clamp(1, 16) as u32;
        let Some(bw) = self.size.0.max(1).checked_mul(scale) else {
            return false;
        };
        let Some(bh) = self.size.1.max(1).checked_mul(scale) else {
            return false;
        };
        let need_new = match &self.pool {
            Some(p) if p.w == bw && p.h == bh => false,
            // Resize: recreate the pool immediately even if buffers
            // are busy. Waiting for releases here deadlocks (the
            // compositor holds the old buffers until a new attach).
            _ => true,
        };
        if need_new {
            self.make_pool(qh, bw, bh);
        }
        if std::mem::take(&mut self.blink_only) {
            return self.patch_caret(bw, bh, scale);
        }
        let idx = {
            let Some(p) = self.pool.as_ref() else {
                return false;
            };
            if p.w != bw || p.h != bh {
                return false;
            }
            if p.busy[0] && p.busy[1] {
                self.pending_redraw = true;
                return false;
            }
            if !p.busy[0] {
                0
            } else {
                1
            }
        };
        self.front_idx = Some(idx);
        let (base, buffer) = {
            let Some(pool) = self.pool.as_ref() else {
                return false;
            };
            let one = (bw * bh * 4) as usize;
            (
                unsafe { pool.map.add(idx * one) },
                pool.buffers[idx].clone(),
            )
        };
        // Draw straight into the released SHM buffer: no full-window
        // clear and no copy into the pool afterwards.
        let img = match unsafe {
            cairo::ImageSurface::create_for_data_unsafe(
                base,
                cairo::Format::ARgb32,
                bw as i32,
                bh as i32,
                (bw * 4) as i32,
            )
        } {
            Ok(s) => s,
            Err(_) => return false,
        };
        {
            let ctx = cairo::Context::new(&img).unwrap();
            ctx.scale(scale as f64, scale as f64);
            // Draw with the caret hidden, snapshot its band, then put
            // the caret on top: a blink can later restore the band and
            // repaint just the caret.
            let want_caret = self.blink_visible;
            self.blink_visible = false;
            // Clear before drawing: actions executed at the end of
            // draw_frame may set dirty again.
            self.dirty = false;
            self.draw_frame(&ctx, self.size.0 as f64, self.size.1 as f64);
            self.blink_visible = want_caret;
            self.caret_snap = self.capture_band(base, bw, bh, scale);
            if want_caret {
                self.paint_caret_overlay(&ctx);
            }
        }
        drop(img);
        let Some(pool) = self.pool.as_mut() else {
            return false;
        };
        // This buffer now matches the latest full frame outside the
        // caret band; the spare one is stale until a blink copies it.
        self.buf_valid = [idx == 0, idx == 1];
        pool.busy[idx] = true;
        let surface = self.surface.as_ref().unwrap().clone();
        if self.applied_scale != self.scale {
            // set_buffer_scale is wl_surface v3+.
            if surface.version() >= 3 {
                surface.set_buffer_scale(self.scale.clamp(1, 16));
            }
            self.applied_scale = self.scale;
        }
        surface.attach(Some(&buffer), 0, 0);
        damage(
            &surface,
            self.scale.max(1) as u32,
            0,
            0,
            bw as i32,
            bh as i32,
        );
        surface.commit();
        self.pending_redraw = false;
        // Layout may have changed under a stationary pointer (dialog
        // opened/closed by keyboard): refresh the cursor shape from
        // this frame's rects instead of waiting for motion.
        if self.last_enter_serial != 0 {
            if let (Some(ptr), Some(conn)) = (self.pointer_proxy.clone(), self.conn_stored.clone())
            {
                self.update_pointer_cursor(&ptr, &conn, qh, false);
            }
        }
        true
    }

    /// Device-space rect covering every caret, expanded by a pixel and
    /// clamped to the buffer. `None` when no caret was drawn.
    fn caret_band(&self, bw: u32, bh: u32, scale: u32) -> Option<crate::ui::Rect> {
        let s = scale as f64;
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for r in &self.ui.caret_rects {
            x0 = x0.min(r.x);
            y0 = y0.min(r.y);
            x1 = x1.max(r.x + r.w);
            y1 = y1.max(r.y + r.h);
        }
        if x0 > x1 {
            return None;
        }
        let x = ((x0 - 1.0) * s).floor().max(0.0);
        let y = ((y0 - 1.0) * s).floor().max(0.0);
        let xe = ((x1 + 1.0) * s).ceil().min(bw as f64);
        let ye = ((y1 + 1.0) * s).ceil().min(bh as f64);
        if xe <= x || ye <= y {
            return None;
        }
        Some(crate::ui::Rect::new(x, y, xe - x, ye - y))
    }

    /// Copy the caret band out of a freshly drawn frame.
    fn capture_band(
        &self,
        base: *const u8,
        bw: u32,
        bh: u32,
        scale: u32,
    ) -> Option<(crate::ui::Rect, Vec<u8>)> {
        let band = self.caret_band(bw, bh, scale)?;
        let stride = (bw * 4) as usize;
        let row = band.w as usize * 4;
        let mut data = Vec::with_capacity(row * band.h as usize);
        for y in 0..band.h as usize {
            let off = (band.y as usize + y) * stride + band.x as usize * 4;
            let row = unsafe { std::slice::from_raw_parts(base.add(off), row) };
            data.extend_from_slice(row);
        }
        Some((band, data))
    }

    /// A blink toggled the caret: restore its band from the snapshot
    /// and repaint the caret over it in the spare buffer, then present
    /// that buffer with band-only damage (the rest of the window is
    /// untouched). The attached buffer is never released while on
    /// screen, so a blink must ping-pong to the other buffer; if that
    /// one is stale outside the band (first blink after a full frame)
    /// it is refreshed with one full copy of the front buffer first.
    fn patch_caret(&mut self, bw: u32, bh: u32, scale: u32) -> bool {
        let Some((band, snap)) = self.caret_snap.take() else {
            // No snapshot to patch from (no caret drawn): paint a
            // full frame instead of dropping the repaint.
            self.dirty = true;
            self.blink_only = false;
            return false;
        };
        self.dirty = false;
        if band.x + band.w > bw as f64 || band.y + band.h > bh as f64 {
            // Snapshot no longer fits this buffer size: repaint fully.
            self.caret_snap = Some((band, snap));
            self.dirty = true;
            self.blink_only = false;
            return false;
        }
        let Some(front) = self.front_idx else {
            self.caret_snap = Some((band, snap));
            self.dirty = true;
            self.blink_only = false;
            return false;
        };
        let target = 1 - front;
        {
            let Some(pool) = self.pool.as_ref() else {
                self.caret_snap = Some((band, snap));
                self.dirty = true;
                self.blink_only = false;
                return false;
            };
            if pool.w != bw || pool.h != bh {
                self.caret_snap = Some((band, snap));
                self.dirty = true;
                self.blink_only = false;
                return false;
            }
            if pool.busy[target] {
                // Spare buffer not released yet: retry on its release
                // (the release handler re-runs redraw while dirty).
                self.caret_snap = Some((band, snap));
                self.dirty = true;
                self.blink_only = true;
                return false;
            }
            let stride = (bw * 4) as usize;
            let one = stride * bh as usize;
            let front_base = unsafe { pool.map.add(front * one) };
            let base = unsafe { pool.map.add(target * one) };
            if !self.buf_valid[target] {
                // The spare buffer is stale outside the band: refresh
                // it with one full copy of the front buffer (read-only
                // access to the attached buffer is safe).
                unsafe { std::ptr::copy_nonoverlapping(front_base, base, one) };
            }
            for y in 0..band.h as usize {
                let off = (band.y as usize + y) * stride + band.x as usize * 4;
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        snap.as_ptr().add(y * band.w as usize * 4),
                        base.add(off),
                        band.w as usize * 4,
                    );
                }
            }
            if self.blink_visible {
                if let Ok(img) = unsafe {
                    cairo::ImageSurface::create_for_data_unsafe(
                        base,
                        cairo::Format::ARgb32,
                        bw as i32,
                        bh as i32,
                        (bw * 4) as i32,
                    )
                } {
                    let ctx = cairo::Context::new(&img).unwrap();
                    ctx.scale(scale as f64, scale as f64);
                    self.paint_caret_overlay(&ctx);
                }
            }
            self.buf_valid[target] = true;
        }
        let Some(pool) = self.pool.as_mut() else {
            self.caret_snap = Some((band, snap));
            return false;
        };
        pool.busy[target] = true;
        let buffer = pool.buffers[target].clone();
        let surface = self.surface.as_ref().unwrap().clone();
        surface.attach(Some(&buffer), 0, 0);
        damage(
            &surface,
            self.scale.max(1) as u32,
            band.x as i32,
            band.y as i32,
            band.w as i32,
            band.h as i32,
        );
        surface.commit();
        self.front_idx = Some(target);
        self.caret_snap = Some((band, snap));
        true
    }

    fn make_pool(&mut self, qh: &QueueHandle<Self>, bw: u32, bh: u32) {
        let Some(shm) = self.shm.as_ref() else {
            return;
        };
        if let Some(old) = self.pool.take() {
            old.buffers[0].destroy();
            old.buffers[1].destroy();
            old.pool.destroy();
        }
        self.caret_snap = None;
        self.front_idx = None;
        self.buf_valid = [false, false];
        // Anonymous in-memory file for the pool: a predictable
        // /tmp name could be pre-created as a symlink and truncated
        // by us (or clobbered by another instance).
        let memfd = {
            let name = std::ffi::CString::new("waypad-shm").unwrap();
            let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
            if fd >= 0 {
                Some(unsafe { File::from_raw_fd(fd) })
            } else {
                None
            }
        };
        let file = match memfd {
            Some(f) => f,
            None => {
                // No memfd: a unique name created with O_EXCL, which
                // never follows or reuses an existing entry.
                let path = std::env::temp_dir().join(format!(
                    "waypad-{}-{:x}.img",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                ));
                let Ok(file) = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&path)
                else {
                    return;
                };
                let _ = std::fs::remove_file(&path);
                file
            }
        };
        let Some(one) = (bw as u64)
            .checked_mul(bh as u64)
            .and_then(|v| v.checked_mul(4))
        else {
            return;
        };
        let total = one.saturating_mul(2);
        // wl_shm_pool.create_pool takes a signed 32-bit size and the
        // wl_buffer stride is signed too; reject dimensions that do
        // not fit instead of overflowing.
        let Some(stride) = bw.checked_mul(4).filter(|s| *s <= i32::MAX as u32) else {
            return;
        };
        if total > i32::MAX as u64 {
            return;
        }
        if file.set_len(total).is_err() {
            return;
        }
        let Ok(map_len) = usize::try_from(total) else {
            return;
        };
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                std::os::fd::AsRawFd::as_raw_fd(&file),
                0,
            )
        };
        if map == libc::MAP_FAILED {
            return;
        }
        let pool = shm.create_pool(file.as_fd(), total as i32, qh, ());
        let gen = self.next_pool_gen;
        self.next_pool_gen += 1;
        let mk = |qh: &QueueHandle<Self>, off: i32, ud: usize| {
            pool.create_buffer(
                off,
                bw as i32,
                bh as i32,
                stride as i32,
                wl_shm::Format::Argb8888,
                qh,
                ud,
            )
        };
        let buffers = [mk(qh, 0, gen * 2), mk(qh, one as i32, gen * 2 + 1)];
        self.pool = Some(PoolData {
            map: map as *mut u8,
            map_len,
            pool,
            buffers,
            busy: [false, false],
            w: bw,
            h: bh,
            gen,
        });
    }

    // ---- clipboard ----

    fn ensure_data_device(&mut self, qh: &QueueHandle<Self>) {
        if self.data_device.is_some() {
            return;
        }
        if let (Some(mgr), Some(seat)) = (self.data_manager.as_ref(), self.seat.as_ref()) {
            self.data_device = Some(mgr.get_data_device(seat, qh, ()));
        }
    }

    pub fn set_clipboard(&mut self, qh: &QueueHandle<Self>, text: String) {
        self.clipboard_text = text;
        self.own_clipboard = true;
        let (Some(mgr), Some(dev)) = (self.data_manager.as_ref(), self.data_device.as_ref()) else {
            return;
        };
        if let Some(old) = self.data_source.take() {
            old.destroy();
        }
        let src = mgr.create_data_source(qh, ());
        src.offer("text/plain;charset=utf-8".to_string());
        src.offer("text/plain".to_string());
        src.offer("UTF8_STRING".to_string());
        dev.set_selection(Some(&src), self.serial);
        self.expect_own_offer = true;
        self.data_source = Some(src);
    }

    pub fn clipboard_text(&mut self, conn: &Connection) -> Option<String> {
        if self.own_clipboard && self.data_offer.as_ref().is_some_and(|(_, _, own)| *own) {
            return Some(self.clipboard_text.clone());
        }
        let (offer, mimes, _) = self.data_offer.as_ref()?;
        let mime = [
            "text/plain;charset=utf-8",
            "text/plain",
            "UTF8_STRING",
            "STRING",
        ]
        .into_iter()
        .find(|m| mimes.iter().any(|x| x.as_str() == *m))?
        .to_string();
        self.receive_offer_text(conn, offer, &mime)
    }

    fn receive_offer_text(
        &self,
        conn: &Connection,
        offer: &wl_data_offer::WlDataOffer,
        mime: &str,
    ) -> Option<String> {
        let mut fds = [0i32; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return None;
        }
        unsafe {
            let flags = libc::fcntl(fds[0], libc::F_GETFL);
            libc::fcntl(fds[0], libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
        offer.receive(mime.to_string(), unsafe {
            std::os::fd::BorrowedFd::borrow_raw(fds[1])
        });
        unsafe { libc::close(fds[1]) };
        // Flush while the other side may be blocked writing.
        let _ = conn.flush();
        let mut rd = unsafe { File::from_raw_fd(fds[0]) };
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let mut eof = false;
        // Bounded wait: a clipboard owner that never writes must not
        // freeze the event loop for seconds. The request may still be
        // queued, so flush on every idle poll. Only an EOF-terminated
        // transfer counts as complete (no truncated pastes).
        let deadline = Instant::now() + Duration::from_millis(500);
        for _ in 0..400 {
            if Instant::now() >= deadline {
                break;
            }
            let mut pfd = libc::pollfd {
                fd: rd.as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let r = unsafe { libc::poll(&mut pfd, 1, 10) };
            if r > 0 {
                match rd.read(&mut buf) {
                    Ok(0) => {
                        eof = true;
                        break;
                    }
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
            } else {
                // The receive request may still be queued.
                let _ = conn.flush();
            }
        }
        if eof && !out.is_empty() {
            Some(String::from_utf8_lossy(&out).into_owned())
        } else {
            None
        }
    }

    // ---- cursor ----

    fn note_pointer_enter(
        &mut self,
        pointer: &wl_pointer::WlPointer,
        qh: &QueueHandle<Self>,
        serial: u32,
    ) {
        if let Some(d) = self
            .cursor_devices
            .iter_mut()
            .find(|d| &d.pointer == pointer)
        {
            d.enter_serial = serial;
            return;
        }
        if let Some(manager) = self.cursor_shape_manager.clone() {
            let device = manager.get_pointer(pointer, qh, ());
            self.cursor_devices.push(CursorDevice {
                pointer: pointer.clone(),
                device,
                enter_serial: serial,
                shape: None,
            });
        }
    }

    fn update_pointer_cursor(
        &mut self,
        pointer: &wl_pointer::WlPointer,
        conn: &Connection,
        qh: &QueueHandle<Self>,
        force: bool,
    ) {
        let (x, y) = self.ui.pointer;
        // Topmost (last pushed) cursor hit rect from the shared
        // waygui registry: text fields/editor text area register
        // Text, links register Pointer, dialogs/overlays register
        // Default so they mask sidebar/splitter affordances beneath.
        let cursor_at = self
            .ui
            .cursor_rects
            .iter()
            .rev()
            .find(|(r, _)| r.contains(x, y))
            .map(|(_, k)| *k);
        // When we draw our own frame (CSD), the window edges are
        // resize affordances; they win over text/link shapes.
        let edge = if self.csd_active {
            csd_edge_shape(
                x,
                y,
                self.size.0 as f64,
                self.size.1 as f64,
                self.toplevel_maximized,
            )
        } else {
            None
        };
        let desired = if let Some(s) = edge {
            s
        } else if let Some(kind) = cursor_at {
            match kind {
                CursorKind::Text => CursorShape::Text,
                CursorKind::Pointer => CursorShape::Pointer,
                CursorKind::EwResize => CursorShape::EwResize,
                CursorKind::NsResize => CursorShape::NsResize,
                CursorKind::NwseResize => CursorShape::NwseResize,
                CursorKind::NeswResize => CursorShape::NeswResize,
                _ => CursorShape::Arrow,
            }
        } else if self.sidebar_edge_at(x, y) {
            CursorShape::EwResize
        } else if self.splitter_at(x, y).is_some() {
            let dir = self.splitter_at(x, y).unwrap().dir;
            match dir {
                waypad_core::SplitDir::Row => CursorShape::EwResize,
                waypad_core::SplitDir::Column => CursorShape::NsResize,
            }
        } else {
            CursorShape::Arrow
        };
        if self.cursor_shape_manager.is_some() {
            let pos = self
                .cursor_devices
                .iter()
                .position(|d| &d.pointer == pointer);
            if let Some(pos) = pos {
                let d = &mut self.cursor_devices[pos];
                if !force && d.shape == Some(desired) {
                    return;
                }
                if d.enter_serial == 0 {
                    return;
                }
                let shape = match desired {
                    CursorShape::Arrow => CursorShapeEnum::Default,
                    CursorShape::Text => CursorShapeEnum::Text,
                    CursorShape::Pointer => CursorShapeEnum::Pointer,
                    CursorShape::EwResize => CursorShapeEnum::EwResize,
                    CursorShape::NsResize => CursorShapeEnum::NsResize,
                    CursorShape::NwseResize => CursorShapeEnum::NwseResize,
                    CursorShape::NeswResize => CursorShapeEnum::NeswResize,
                };
                d.device.set_shape(d.enter_serial, shape);
                d.shape = Some(desired);
                self.cursor_shape = Some(desired);
                return;
            }
        }
        if !force && self.cursor_shape == Some(desired) && self.cursor_surface.is_some() {
            return;
        }
        let Some(shm) = self.shm.clone() else {
            return;
        };
        let Some(compositor) = self.compositor.clone() else {
            return;
        };
        if self.cursor_theme.is_none() {
            self.cursor_theme = wayland_cursor::CursorTheme::load_or(conn, shm, "default", 24).ok();
        }
        let Some(theme) = self.cursor_theme.as_mut() else {
            return;
        };
        let name = match desired {
            CursorShape::Arrow => "left_ptr",
            CursorShape::Text => "xterm",
            CursorShape::Pointer => "pointer",
            CursorShape::EwResize => "ew-resize",
            CursorShape::NsResize => "ns-resize",
            CursorShape::NwseResize => "nwse-resize",
            CursorShape::NeswResize => "nesw-resize",
        };
        let mut grabbed = theme.get_cursor(name).map(|c| {
            let img = &c[0];
            (img.clone(), img.hotspot())
        });
        if grabbed.is_none() {
            grabbed = theme.get_cursor("left_ptr").map(|c| {
                let img = &c[0];
                (img.clone(), img.hotspot())
            });
        }
        let Some((buffer, hotspot)) = grabbed else {
            return;
        };
        if self.cursor_surface.is_none() {
            self.cursor_surface = Some(compositor.create_surface(qh, ()));
        }
        let surface = self.cursor_surface.as_ref().unwrap();
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        let serial = if self.last_enter_serial != 0 {
            self.last_enter_serial
        } else {
            self.serial
        };
        pointer.set_cursor(serial, Some(surface), hotspot.0 as i32, hotspot.1 as i32);
        self.cursor_shape = Some(desired);
    }
}

// ---------------------------------------------------------------- dispatch

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore WpCursorShapeManagerV1);
delegate_noop!(App: ignore WpCursorShapeDeviceV1);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(App: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(App: ignore xdg_session_manager_v1::XdgSessionManagerV1);

impl Dispatch<wl_registry::WlRegistry, ()> for App {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match &interface[..] {
                "wl_compositor" => {
                    let comp = registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(5),
                        qh,
                        (),
                    );
                    state.surface = Some(comp.create_surface(qh, ()));
                    state.compositor = Some(comp);
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind::<wl_shm::WlShm, _, _>(name, 1, qh, ()));
                }
                "wl_seat" => {
                    state.seat =
                        Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ()));
                    state.ensure_data_device(qh);
                }
                "wl_data_device_manager" => {
                    state.data_manager = Some(
                        registry.bind::<wl_data_device_manager::WlDataDeviceManager, _, _>(
                            name,
                            version.min(3),
                            qh,
                            (),
                        ),
                    );
                    state.ensure_data_device(qh);
                }
                "wl_output" => {
                    registry.bind::<wl_output::WlOutput, _, _>(name, version.min(2), qh, ());
                }
                "wp_cursor_shape_manager_v1" => {
                    state.cursor_shape_manager = Some(
                        registry.bind::<WpCursorShapeManagerV1, _, _>(name, version.min(2), qh, ()),
                    );
                }
                "zxdg_decoration_manager_v1" => {
                    state.decoration_manager = Some(
                        registry.bind::<zxdg_decoration_manager_v1::ZxdgDecorationManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ),
                    );
                }
                "xdg_wm_base" => {
                    state.wm_base = Some(registry.bind::<xdg_wm_base::XdgWmBase, _, _>(
                        name,
                        version.min(2),
                        qh,
                        (),
                    ));
                }
                "xdg_session_manager_v1" => {
                    state.session_manager = Some(
                        registry.bind::<xdg_session_manager_v1::XdgSessionManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ),
                    );
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            if let WEnum::Value(mode) = mode {
                state.csd_active = mode == zxdg_toplevel_decoration_v1::Mode::ClientSide;
                state.mark_dirty();
            }
        }
    }
}

impl Dispatch<xdg_session_v1::XdgSessionV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &xdg_session_v1::XdgSessionV1,
        event: xdg_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // New compositor session: persist its id for the next
            // launch (only an adopting instance may replace it - see
            // `may_adopt_session`); autosave writes it into the
            // primary session or this window's slot file.
            xdg_session_v1::Event::Created { session_id } if state.session_adopt => {
                state.session_id = Some(session_id);
                state.session_dirty = true;
            }
            xdg_session_v1::Event::Restored => {}
            // Another client took over the session: our handles are
            // inert now.
            xdg_session_v1::Event::Replaced => {
                if let Some(ts) = state.toplevel_session.take() {
                    ts.destroy();
                }
                if let Some(session) = state.session.take() {
                    session.destroy();
                }
                state.session_adopt = false;
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_toplevel_session_v1::XdgToplevelSessionV1, ()> for App {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel_session_v1::XdgToplevelSessionV1,
        event: xdg_toplevel_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // Compositor-restored state (incl. maximized) wins over
            // the session-based maximize request.
            xdg_toplevel_session_v1::Event::Restored => state.maximize_pending = false,
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for App {
    fn event(
        _: &mut Self,
        wm_base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for App {
    fn event(
        state: &mut Self,
        xs: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xs.ack_configure(serial);
            state.configured = true;
            state.mark_dirty();
            xs.set_window_geometry(0, 0, state.size.0 as i32, state.size.1 as i32);
            if state.maximize_pending {
                state.maximize_pending = false;
                if let Some(tl) = state.toplevel.as_ref() {
                    tl.set_maximized();
                }
            }
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for App {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Close => {
                // Compositor close button: this window only, and
                // not restored next launch (see `shutdown`).
                if state.dialog.is_none() {
                    state.request_close_window();
                }
            }
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                // 4 = activated (the caret only blinks while active).
                let activated = states.iter().any(|s| *s == 4);
                if activated != state.activated {
                    state.activated = activated;
                    if !activated {
                        // No keys repeat into an inactive window, and
                        // modifiers can no longer be trusted to get
                        // their releases here.
                        state.repeat = None;
                        state.shift_down = false;
                        state.ctrl_down = false;
                        state.alt_down = false;
                    }
                    // Steady caret while inactive; the switch itself
                    // needs one repaint.
                    state.blink_visible = true;
                    state.blink_last = Instant::now();
                    state.mark_dirty();
                }
                let maximized = states.iter().any(|s| *s == 1);
                if width > 0 && height > 0 {
                    state.size = (width as u32, height as u32);
                    state.mark_dirty();
                }
                state.toplevel_maximized = maximized;
                if !maximized && width > 0 && height > 0 {
                    state.normal_size = (width as u32, height as u32);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, usize> for App {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        idx: &usize,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            if let Some(p) = state.pool.as_mut() {
                if *idx / 2 == p.gen {
                    p.busy[*idx % 2] = false;
                }
            }
            if state.pending_redraw || state.dirty {
                state.redraw(qh);
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for App {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Scale { factor } = event {
            if factor > 0 {
                state
                    .output_scales
                    .insert(output.id().protocol_id(), factor);
                state.recompute_scale();
            }
        }
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for App {
    fn event(
        state: &mut Self,
        _: &wl_surface::WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_surface::Event::Enter { output } => {
                state.entered_outputs.insert(output.id().protocol_id());
                state.recompute_scale();
            }
            wl_surface::Event::Leave { output } => {
                state.entered_outputs.remove(&output.id().protocol_id());
                state.recompute_scale();
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for App {
    fn event(
        state: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            // `release` is wl_keyboard/wl_pointer v3+: on older
            // compositors just drop the proxy.
            if caps.contains(wl_seat::Capability::Keyboard) {
                if state.keyboard_proxy.is_none() {
                    state.keyboard_proxy = Some(seat.get_keyboard(qh, ()));
                }
            } else if let Some(old) = state.keyboard_proxy.take() {
                if old.version() >= 3 {
                    old.release();
                }
                // The seat lost its keyboard: drop everything that
                // came with it.
                state.keyboard = None;
                state.repeat = None;
                state.shift_down = false;
                state.ctrl_down = false;
                state.alt_down = false;
                state.mark_dirty();
            }
            if caps.contains(wl_seat::Capability::Pointer) {
                if state.pointer_proxy.is_none() {
                    state.pointer_proxy = Some(seat.get_pointer(qh, ()));
                }
            } else if let Some(old) = state.pointer_proxy.take() {
                if old.version() >= 3 {
                    old.release();
                }
                // Unplugged mid-drag: no release event will arrive, so
                // drop all held-button/drag state as well as stale
                // cursor-shape devices tied to the old pointer.
                state.left_down = false;
                state.middle_down = false;
                state.dragging_split = None;
                state.selecting = None;
                state.sb_drag = None;
                state.column_drag = None;
                state.tab_drag = None;
                state.sidebar_dragging = false;
                for d in state.cursor_devices.drain(..) {
                    d.device.destroy();
                }
                state.cursor_shape = None;
                state.last_enter_serial = 0;
                state.mark_dirty();
            }
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if std::env::var_os("WAYPAD_DEBUG").is_some() {
                    eprintln!("kbd: keymap format={format:?} size={size}");
                }
                if let WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) = format {
                    let mut bytes = vec![0u8; size as usize];
                    let mut file = File::from(fd);
                    // The keymap fd's offset is unspecified: rewind.
                    let _ = file.seek(std::io::SeekFrom::Start(0));
                    let _ = file.read_exact(&mut bytes);
                    let text = String::from_utf8_lossy(&bytes)
                        .trim_end_matches('\0')
                        .to_string();
                    let ctx = Context::new(xkb::CONTEXT_NO_FLAGS);
                    if let Some(keymap) = Keymap::new_from_string(
                        &ctx,
                        text,
                        xkb::KEYMAP_FORMAT_TEXT_V1,
                        xkb::KEYMAP_COMPILE_NO_FLAGS,
                    ) {
                        let mask = |name: &str| {
                            let i = keymap.mod_get_index(name);
                            if i == xkb::MOD_INVALID {
                                0
                            } else {
                                1u32 << i
                            }
                        };
                        let (ctrl_mask, shift_mask, alt_mask) =
                            (mask("Control"), mask("Shift"), mask("Mod1"));
                        state.keyboard = Some(Kbd {
                            state: State::new(&keymap),
                            keymap,
                            ctrl_mask,
                            shift_mask,
                            alt_mask,
                        });
                    }
                }
            }
            wl_keyboard::Event::Enter { serial, .. } => {
                state.serial = serial;
                if std::env::var_os("WAYPAD_DEBUG").is_some() {
                    eprintln!("kbd: enter serial={serial}");
                }
            }
            wl_keyboard::Event::Leave { .. } => {
                // Keys held now belong to the newly focused surface:
                // their releases will be delivered there, never here.
                // Drop the repeat (it used to fire forever in the
                // background) and rebuild the xkb state so no key stays
                // logically pressed, then clear the cached modifiers.
                state.repeat = None;
                state.shift_down = false;
                state.ctrl_down = false;
                state.alt_down = false;
                if let Some(kbd) = state.keyboard.as_mut() {
                    kbd.state = State::new(&kbd.keymap);
                }
                state.mark_dirty();
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                if let Some(kbd) = state.keyboard.as_mut() {
                    kbd.state.update_mask(
                        mods_depressed,
                        mods_latched,
                        mods_locked,
                        group,
                        group,
                        group,
                    );
                    let m = kbd.state.serialize_mods(
                        STATE_MODS_DEPRESSED | STATE_MODS_LATCHED | STATE_MODS_LOCKED,
                    );
                    state.shift_down = kbd.shift_mask != 0 && m & kbd.shift_mask != 0;
                    state.ctrl_down = kbd.ctrl_mask != 0 && m & kbd.ctrl_mask != 0;
                    state.alt_down = kbd.alt_mask != 0 && m & kbd.alt_mask != 0;
                }
            }
            wl_keyboard::Event::Key {
                serial,
                key,
                state: key_state,
                ..
            } => {
                state.serial = serial;
                if std::env::var_os("WAYPAD_DEBUG").is_some() {
                    eprintln!("kbd: key code={key} state={key_state:?}");
                }
                if let WEnum::Value(wl_keyboard::KeyState::Pressed) = key_state {
                    let Some(kbd) = state.keyboard.as_mut() else {
                        if std::env::var_os("WAYPAD_DEBUG").is_some() {
                            eprintln!("kbd: no keymap loaded, dropping key");
                        }
                        return;
                    };
                    let kc: xkb::Keycode = (key + 8).into();
                    kbd.state.update_key(kc, KeyDirection::Down);
                    let sym = kbd.state.key_get_one_sym(kc);
                    let mods = kbd.state.serialize_mods(
                        STATE_MODS_DEPRESSED | STATE_MODS_LATCHED | STATE_MODS_LOCKED,
                    );
                    let ctrl = kbd.ctrl_mask != 0 && mods & kbd.ctrl_mask != 0;
                    let shift = kbd.shift_mask != 0 && mods & kbd.shift_mask != 0;
                    let alt = kbd.alt_mask != 0 && mods & kbd.alt_mask != 0;
                    let utf8 = xkb::keysym_to_utf8(sym);
                    let raw = sym.raw();
                    // Client-side repeat: arm for non-modifier keys
                    // that make sense to repeat (never Ctrl chords:
                    // a held Ctrl+W must not close tabs in a burst).
                    if !is_modifier_sym(raw) && repeatable(raw, ctrl, &utf8) {
                        state.repeat = Some(KeyRepeat {
                            key,
                            sym: raw,
                            utf8: utf8.clone(),
                            ctrl,
                            shift,
                            alt,
                            next: Instant::now() + Duration::from_millis(400),
                            interval: Duration::from_millis(33),
                        });
                    } else {
                        state.repeat = None;
                    }
                    if state.ui.focus.is_some() || state.dialog_field_focused() {
                        // File/quit chords stay global while a text
                        // field owns the keyboard, but never behind a
                        // modal dialog or open menu.
                        let global = state.dialog.is_none()
                            && state.ui.open_menu.is_none()
                            && state.ctx_menu.is_none()
                            && ctrl
                            && matches!(
                                raw,
                                xkbcommon::xkb::keysyms::KEY_s
                                    | xkbcommon::xkb::keysyms::KEY_n
                                    | xkbcommon::xkb::keysyms::KEY_o
                                    | xkbcommon::xkb::keysyms::KEY_p
                                    | xkbcommon::xkb::keysyms::KEY_w
                                    | xkbcommon::xkb::keysyms::KEY_q
                            );
                        if global {
                            state.on_key(qh, conn, raw, ctrl, shift, alt, &utf8);
                        } else {
                            state.ui.push_key(ui::KeyEv {
                                sym: raw,
                                ctrl,
                                shift,
                                utf8,
                            });
                        }
                    } else {
                        state.on_key(qh, conn, raw, ctrl, shift, alt, &utf8);
                    }
                    if std::env::var_os("WAYPAD_DEBUG").is_some() {
                        eprintln!(
                            "key: sym={raw:x} ctrl={ctrl} shift={shift} alt={alt} utf8={:?} focus={:?} caret={:?}",
                            xkb::keysym_to_utf8(sym),
                            state.ui.focus,
                            state.active_doc().map(|d| d.caret)
                        );
                    }
                    state.mark_dirty();
                    state.reset_blink();
                } else if let Some(kbd) = state.keyboard.as_mut() {
                    let kc: xkb::Keycode = (key + 8).into();
                    kbd.state.update_key(kc, KeyDirection::Up);
                    if state.repeat.as_ref().is_some_and(|r| r.key == key) {
                        state.repeat = None;
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(
        state: &mut Self,
        pointer: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => {
                state.serial = serial;
                state.last_enter_serial = serial;
                state.ui.on_move(surface_x, surface_y);
                state.note_pointer_enter(pointer, qh, serial);
                state.update_pointer_cursor(pointer, conn, qh, true);
                if std::env::var_os("WAYPAD_DEBUG").is_some() {
                    eprintln!("ptr: enter at {surface_x},{surface_y}");
                }
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                state.ui.on_move(surface_x, surface_y);
                state.update_pointer_cursor(pointer, conn, qh, false);
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state: btn_state,
                ..
            } => {
                state.serial = serial;
                if std::env::var_os("WAYPAD_DEBUG").is_some() {
                    eprintln!(
                        "ptr: button {button:x} {btn_state:?} at {:?}",
                        state.ui.pointer
                    );
                }
                let (x, y) = state.ui.pointer;
                match btn_state {
                    WEnum::Value(wl_pointer::ButtonState::Pressed) => {
                        if button == 0x110 {
                            state.ui.on_press(x, y);
                            state.left_down = true;
                            let now = Instant::now();
                            let double = state.last_click.is_some_and(|(t, lx, ly)| {
                                now.duration_since(t) < Duration::from_millis(400)
                                    && (lx - x).abs() < 4.0
                                    && (ly - y).abs() < 4.0
                            });
                            state.on_pointer_press(x, y, double);
                            state.last_click = Some((now, x, y));
                        } else if button == 0x111 {
                            state.ui.on_right_press(x, y);
                        } else if button == 0x112 {
                            state.ui.on_middle_press(x, y);
                            state.middle_down = true;
                        }
                        state.update_pointer_cursor(pointer, conn, qh, true);
                    }
                    WEnum::Value(wl_pointer::ButtonState::Released) if button == 0x110 => {
                        state.ui.on_release(x, y);
                        state.left_down = false;
                        state.dragging_split = None;
                        state.sb_drag = None;
                        state.column_drag = None;
                    }
                    WEnum::Value(wl_pointer::ButtonState::Released) if button == 0x112 => {
                        state.middle_down = false;
                        state.column_drag = None;
                    }
                    WEnum::Value(wl_pointer::ButtonState::Released) => {}
                    _ => {}
                }
            }
            wl_pointer::Event::AxisDiscrete { .. } => {
                // Ignored on purpose: for every axis_discrete the
                // compositor also sends the matching axis event, which
                // carries the same scroll. Acting on both applied every
                // wheel notch twice.
            }
            wl_pointer::Event::Axis { axis, value, .. } => match axis {
                WEnum::Value(wl_pointer::Axis::VerticalScroll) => {
                    // One accumulator for both uses: a wheel notch is
                    // ±10 (one step), touchpad deltas add up to one.
                    state.ui.wheel_y_acc += value / 10.0;
                    let steps = state.ui.wheel_y_acc.trunc() as i64;
                    if steps != 0 {
                        state.ui.wheel_y_acc -= steps as f64;
                        if state.ctrl_down {
                            // Ctrl+wheel zooms, like every text editor.
                            // Wheel down (positive) zooms out.
                            let fs = (state.settings.font_size - steps as f64).clamp(8.0, 32.0);
                            state.settings.font_size = fs;
                            state.session_dirty = true;
                        } else {
                            state.ui.on_wheel(steps);
                        }
                    }
                }
                WEnum::Value(wl_pointer::Axis::HorizontalScroll) => {
                    state.ui.wheel_x_acc += value / 10.0;
                    let steps = state.ui.wheel_x_acc.trunc() as i64;
                    if steps != 0 {
                        state.ui.wheel_x_acc -= steps as f64;
                        state.ui.on_wheel_x(steps);
                    }
                }
                _ => {}
            },
            _ => {}
        }
        state.mark_dirty();
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    wayland_client::event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ())
    ]);

    fn event(
        state: &mut Self,
        _: &wl_data_device::WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Enter {
                serial,
                surface,
                id,
                ..
            } => {
                // Drag-and-drop: accept file drops over our surface.
                if let Some(id) = id {
                    let ours = state.surface.as_ref() == Some(&surface);
                    let mimes = match state.pending_offer.take() {
                        Some((pending, mimes)) if pending == id => mimes,
                        Some((stale, _)) => {
                            stale.destroy();
                            Vec::new()
                        }
                        None => Vec::new(),
                    };
                    let source_actions = state
                        .pending_source_actions
                        .take()
                        .unwrap_or(DndAction::Copy | DndAction::Move);
                    let accepted_actions = source_actions & (DndAction::Copy | DndAction::Move);
                    if ours
                        && mimes.iter().any(|m| m == "text/uri-list")
                        && !accepted_actions.is_empty()
                    {
                        // set_actions is wl_data_offer v3+; only offer
                        // actions the drag source actually supports.
                        if id.version() >= 3 {
                            let preferred = if accepted_actions.contains(DndAction::Copy) {
                                DndAction::Copy
                            } else {
                                DndAction::Move
                            };
                            id.set_actions(accepted_actions, preferred);
                            state.drop_source_actions = Some(source_actions);
                        }
                        id.accept(serial, Some("text/uri-list".to_string()));
                        state.drop_offer = Some(id);
                        state.drop_mimes = mimes;
                        state.drop_action = None;
                    } else {
                        id.destroy();
                        state.drop_offer = None;
                        state.drop_mimes = Vec::new();
                        state.drop_source_actions = None;
                        state.drop_action = None;
                    }
                }
            }
            wl_data_device::Event::Motion { .. } => {}
            wl_data_device::Event::Leave => {
                // The offer object is ours to destroy: dropping the
                // proxy would leak one server object per drag.
                if let Some(offer) = state.drop_offer.take() {
                    offer.destroy();
                }
                state.drop_mimes = Vec::new();
                state.drop_source_actions = None;
                state.drop_action = None;
            }
            wl_data_device::Event::Drop => {
                if let Some(offer) = state.drop_offer.take() {
                    let has_uri = state.drop_mimes.iter().any(|m| m == "text/uri-list");
                    let action = state.drop_action.take();
                    state.drop_mimes = Vec::new();
                    state.drop_source_actions = None;
                    let mut received = false;
                    if has_uri {
                        if let Some(text) = state.receive_offer_text(conn, &offer, "text/uri-list")
                        {
                            received = true;
                            for path in app::parse_uri_list(&text) {
                                state.open_path(&path);
                            }
                            state.mark_dirty();
                        }
                    }
                    // v3+: tell the source the drop completed with a
                    // non-null mime and a chosen action; otherwise just
                    // destroy (cancels the drag).
                    if offer.version() >= 3 && received && action.is_some_and(|a| !a.is_empty()) {
                        offer.finish();
                    }
                    offer.destroy();
                }
            }
            wl_data_device::Event::DataOffer { id } => {
                if let Some((old, _)) = state.pending_offer.take() {
                    old.destroy();
                }
                state.pending_source_actions = None;
                state.pending_offer = Some((id, Vec::new()));
            }
            wl_data_device::Event::Selection { id } => {
                if let Some((old, _, _)) = state.data_offer.take() {
                    old.destroy();
                }
                let own = id.is_some() && state.expect_own_offer;
                state.expect_own_offer = false;
                if !own {
                    state.own_clipboard = false;
                }
                state.pending_source_actions = None;
                state.data_offer = id.map(|offer| {
                    let mimes = match state.pending_offer.take() {
                        Some((pending, mimes)) if pending == offer => mimes,
                        Some((stale, _)) => {
                            stale.destroy();
                            Vec::new()
                        }
                        None => Vec::new(),
                    };
                    (offer, mimes, own)
                });
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, ()> for App {
    fn event(
        state: &mut Self,
        offer: &wl_data_offer::WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_offer::Event::Offer { mime_type } => {
                if let Some((pending, mimes)) = state.pending_offer.as_mut() {
                    if pending == offer {
                        mimes.push(mime_type);
                        return;
                    }
                }
                if let Some((stored, mimes, _)) = state.data_offer.as_mut() {
                    if stored == offer {
                        mimes.push(mime_type);
                    }
                }
            }
            wl_data_offer::Event::SourceActions { source_actions } => {
                if let WEnum::Value(actions) = source_actions {
                    if state
                        .pending_offer
                        .as_ref()
                        .is_some_and(|(pending, _)| pending == offer)
                    {
                        state.pending_source_actions = Some(actions);
                    }
                    if state.drop_offer.as_ref().is_some_and(|o| o == offer) {
                        state.drop_source_actions = Some(actions);
                        let accepted = actions & (DndAction::Copy | DndAction::Move);
                        if offer.version() >= 3 && !accepted.is_empty() {
                            let preferred = if accepted.contains(DndAction::Copy) {
                                DndAction::Copy
                            } else {
                                DndAction::Move
                            };
                            offer.set_actions(accepted, preferred);
                        }
                    }
                }
            }
            wl_data_offer::Event::Action { dnd_action } => {
                if let WEnum::Value(action) = dnd_action {
                    if state.drop_offer.as_ref().is_some_and(|o| o == offer) {
                        state.drop_action = Some(action);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for App {
    fn event(
        state: &mut Self,
        source: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                // A slow/blocked reader must not freeze the event loop;
                // hand the fd and a text snapshot to a writer thread.
                let text = state.clipboard_text.clone();
                std::thread::spawn(move || {
                    let mut file = File::from(fd);
                    let _ = file.write_all(text.as_bytes());
                    let _ = file.flush();
                });
            }
            wl_data_source::Event::Cancelled => {
                // A delayed Cancelled from a replaced source must not
                // destroy the current clipboard source.
                let is_current = state.data_source.as_ref().is_some_and(|cur| cur == source);
                if is_current {
                    if let Some(old) = state.data_source.take() {
                        old.destroy();
                    }
                    state.own_clipboard = false;
                } else {
                    source.destroy();
                }
            }
            _ => {}
        }
    }
}

/// Dispatch pending Wayland events, waiting at most `timeout_ms`
/// (-1 = forever) for new ones. The timeout gives the caret blink,
/// key repeat and autosave a periodic wakeup.
fn dispatch_timed(
    queue: &mut wayland_client::EventQueue<App>,
    state: &mut App,
    timeout_ms: i32,
) -> Result<usize, String> {
    let n = queue.dispatch_pending(state).map_err(|e| e.to_string())?;
    if n > 0 {
        return Ok(n);
    }
    queue.flush().map_err(|e| e.to_string())?;
    if let Some(guard) = queue.prepare_read() {
        let fd = guard.connection_fd();
        // The second fd is the LSP wake pipe: a language server's
        // reader thread pokes it per message, so responses wake the
        // loop immediately without periodic polling. It is drained
        // in `App::tick` (via `lsp_tick`).
        let wake_fd = state.lsp.wake_fd();
        let mut pfds = [
            libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd.unwrap_or(-1),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds = if wake_fd.is_some() { 2 } else { 1 };
        let r = unsafe { libc::poll(pfds.as_mut_ptr(), nfds, timeout_ms) };
        if r > 0 && (pfds[0].revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP)) != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(e) => {
                    let s = format!("{e:?}");
                    if !s.contains("WouldBlock") {
                        return Err(s);
                    }
                }
            }
        }
        // Timeout/EINTR: dropping the guard cancels the read.
    }
    queue.dispatch_pending(state).map_err(|e| e.to_string())
}

fn is_modifier_sym(sym: u32) -> bool {
    matches!(sym, 0xffe1..=0xffef | 0xfe03 | 0xff7f)
}

/// Keys worth repeating while held (text, navigation, deletion).
fn repeatable(sym: u32, ctrl: bool, utf8: &str) -> bool {
    use xkbcommon::xkb::keysyms::*;
    if ctrl {
        return false;
    }
    if !utf8.is_empty() {
        return true;
    }
    sym == KEY_BackSpace
        || sym == KEY_Delete
        || sym == KEY_Left
        || sym == KEY_Right
        || sym == KEY_Up
        || sym == KEY_Down
        || sym == KEY_Home
        || sym == KEY_End
        || sym == KEY_Page_Up
        || sym == KEY_Page_Down
        || sym == KEY_Return
        || sym == KEY_KP_Enter
        || sym == KEY_Tab
}

fn main() {
    // Exit-all arrives as SIGTERM (from a sibling window's Exit, or
    // the session ending): translate it into the normal save+quit
    // path instead of dying instantly. Exec'd children reset caught
    // signals, so spawned windows install their own (below).
    unsafe {
        libc::signal(libc::SIGTERM, handle_quit_signal as usize);
        libc::signal(libc::SIGINT, handle_quit_signal as usize);
    }
    let mut files: Vec<PathBuf> = Vec::new();
    let mut no_session = false;
    // Internal: this process shows extra window slot `<id>` (spawned
    // by the primary window on New Window / on multi-window restore).
    let mut window_id: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--no-session" => no_session = true,
            "--window" => window_id = args.next(),
            "--version" | "-V" => {
                println!("Waypad {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                println!("Waypad {}", env!("CARGO_PKG_VERSION"));
                println!("usage: waypad [--no-session] [--version] [files...]");
                println!(
                    "LSP: installed servers on PATH are used automatically \
                     (rust-analyzer, clangd, gopls, pyright-langserver, \
                     typescript-language-server); WAYPAD_DISABLE_LSP=1 disables, \
                     WAYPAD_LSP_<LANG> overrides a command line."
                );
                return;
            }
            s if s.starts_with("--window=") => {
                window_id = Some(s["--window=".len()..].to_string());
            }
            _ => {
                let p = PathBuf::from(arg);
                if p.is_file() {
                    files.push(p);
                } else {
                    eprintln!("waypad: not a file: {}", p.display());
                }
            }
        }
    }
    let conn = match Connection::connect_to_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("waypad: cannot connect to Wayland: {e}");
            std::process::exit(1);
        }
    };
    let mut event_queue = conn.new_event_queue();
    let qh = event_queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let paths = Paths::discover();
    let store = match Store::new(paths) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("waypad: cannot create state directories: {e}");
            std::process::exit(1);
        }
    };
    let mut app = match &window_id {
        Some(id) => App::new_for_window(store, id, !no_session, &files),
        None => App::new(store, !no_session, !no_session, &files),
    };
    if app.persist_enabled {
        // Register this process so sibling windows can signal it on
        // Exit, and a relauncher can see it is already running.
        let _ = app.store.write_window_pid(
            app.window_id.as_deref().unwrap_or("main"),
            std::process::id(),
        );
    }
    // Relaunching with several windows saved: spawn one process per
    // extra window that is not already running.
    if !app.pending_window_spawns.is_empty() {
        if let Ok(exe) = std::env::current_exe() {
            for id in app.pending_window_spawns.drain(..) {
                if let Ok(child) = std::process::Command::new(exe.clone())
                    .arg("--window")
                    .arg(&id)
                    .spawn()
                {
                    app.slot_children.push(child.id());
                }
            }
        }
    }
    app.conn_stored = Some(conn.clone());
    app.qh_stored = Some(qh.clone());

    event_queue
        .roundtrip(&mut app)
        .expect("failed to initialize Wayland globals");
    app.maybe_init_xdg_surface(&qh);
    event_queue
        .roundtrip(&mut app)
        .expect("failed to initialize Wayland surface");
    // A global advertised in a later batch still gets its chance.
    app.maybe_init_xdg_surface(&qh);

    // At most one immediate follow-up frame per event batch: a
    // frame that re-marks itself dirty (dialog actions run after
    // drawing) is presented right away instead of waiting for the
    // next timer, but a redraw that cannot make progress (busy
    // buffers, deferred blink) must fall through to dispatching,
    // or the release event that would unblock it never arrives.
    let mut immediate = true;
    while app.running {
        if app.dirty {
            app.redraw(&qh);
        }
        if app.dirty && immediate {
            immediate = false;
            continue;
        }
        let timeout = app.next_timeout_ms();
        if let Err(e) = dispatch_timed(&mut event_queue, &mut app, timeout) {
            eprintln!("waypad: Wayland error: {e}");
            break;
        }
        app.tick(&conn, &qh);
        immediate = true;
    }

    app.shutdown();
    if app.discard_compositor_session {
        if let Some(ts) = app.toplevel_session.take() {
            ts.destroy();
        }
        if let Some(session) = app.session.take() {
            session.remove();
        }
        let _ = conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csd_edge_shape_covers_corners_sides_and_interior() {
        let (w, h) = (800.0, 600.0);
        assert_eq!(
            csd_edge_shape(0.0, 0.0, w, h, false),
            Some(CursorShape::NwseResize)
        );
        assert_eq!(
            csd_edge_shape(799.0, 0.0, w, h, false),
            Some(CursorShape::NeswResize)
        );
        assert_eq!(
            csd_edge_shape(0.0, 599.0, w, h, false),
            Some(CursorShape::NeswResize)
        );
        assert_eq!(
            csd_edge_shape(799.0, 599.0, w, h, false),
            Some(CursorShape::NwseResize)
        );
        assert_eq!(
            csd_edge_shape(0.0, 300.0, w, h, false),
            Some(CursorShape::EwResize)
        );
        assert_eq!(
            csd_edge_shape(799.0, 300.0, w, h, false),
            Some(CursorShape::EwResize)
        );
        assert_eq!(
            csd_edge_shape(400.0, 0.0, w, h, false),
            Some(CursorShape::NsResize)
        );
        assert_eq!(
            csd_edge_shape(400.0, 599.0, w, h, false),
            Some(CursorShape::NsResize)
        );
        assert_eq!(csd_edge_shape(400.0, 300.0, w, h, false), None);
        assert_eq!(
            csd_edge_shape(8.0, 300.0, w, h, false),
            None,
            "8px itself is interior"
        );
        assert_eq!(
            csd_edge_shape(0.0, 0.0, w, h, true),
            None,
            "maximized: no resize"
        );
        assert_eq!(csd_edge_shape(0.0, 0.0, 0.0, 0.0, false), None);
    }
}
