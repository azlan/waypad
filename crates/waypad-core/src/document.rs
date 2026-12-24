//! A text document: buffer + caret/selection + undo/redo + file I/O.
//!
//! Undo is step-based: one user action = one `UndoStep` holding the
//! primitive edits it performed (a selection replacement is a delete
//! followed by an insert in the same step). Consecutive typing or
//! deleting merges into the previous step until the caret moves or
//! another action breaks the group, so one run of typing is one undo step.

use std::io;
use std::path::{Path, PathBuf};

use crate::buffer::{byte_of, char_len, Pos, TextBuffer};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Encoding {
    #[default]
    Utf8,
    Utf16Le,
    Utf16Be,
    Latin1,
}

impl Encoding {
    pub fn label(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
            Encoding::Latin1 => "ISO-8859-1",
        }
    }

    /// Stable key for the session file.
    pub fn key(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf16Le => "utf-16le",
            Encoding::Utf16Be => "utf-16be",
            Encoding::Latin1 => "latin1",
        }
    }

    pub fn from_key(s: &str) -> Encoding {
        match s {
            "utf-16le" => Encoding::Utf16Le,
            "utf-16be" => Encoding::Utf16Be,
            "latin1" => Encoding::Latin1,
            _ => Encoding::Utf8,
        }
    }

    /// Detect the encoding of raw file bytes. Returns the encoding
    /// and whether a BOM was present.
    pub fn detect(bytes: &[u8]) -> (Encoding, bool) {
        if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            return (Encoding::Utf8, true);
        }
        if bytes.starts_with(&[0xFF, 0xFE]) {
            return (Encoding::Utf16Le, true);
        }
        if bytes.starts_with(&[0xFE, 0xFF]) {
            return (Encoding::Utf16Be, true);
        }
        // BOM-less UTF-16 often shows NUL bytes on one byte parity.
        // Checked before UTF-8 validity: "h\0i\0" is technically valid
        // UTF-8 but almost certainly UTF-16. The 1/3 threshold keeps
        // ordinary text with the odd NUL byte from matching.
        if bytes.len() >= 4 && bytes.len() % 2 == 0 {
            let zeros_even = bytes.iter().step_by(2).filter(|b| **b == 0).count();
            let zeros_odd = bytes[1..].iter().step_by(2).filter(|b| **b == 0).count();
            let half = bytes.len() / 2;
            if zeros_odd * 3 >= half {
                return (Encoding::Utf16Le, false);
            }
            if zeros_even * 3 >= half {
                return (Encoding::Utf16Be, false);
            }
        }
        if std::str::from_utf8(bytes).is_ok() {
            return (Encoding::Utf8, false);
        }
        (Encoding::Latin1, false)
    }

    /// Decode file bytes to text (BOM stripped).
    pub fn decode(self, bytes: &[u8]) -> String {
        match self {
            Encoding::Utf8 => {
                let b = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
                String::from_utf8_lossy(b).into_owned()
            }
            Encoding::Utf16Le | Encoding::Utf16Be => {
                let b = bytes
                    .strip_prefix(&[0xFF, 0xFE])
                    .or_else(|| bytes.strip_prefix(&[0xFE, 0xFF]))
                    .unwrap_or(bytes);
                let units: Vec<u16> = b
                    .chunks_exact(2)
                    .map(|c| match self {
                        Encoding::Utf16Le => u16::from_le_bytes([c[0], c[1]]),
                        _ => u16::from_be_bytes([c[0], c[1]]),
                    })
                    .collect();
                String::from_utf16_lossy(&units)
            }
            Encoding::Latin1 => bytes.iter().map(|b| *b as char).collect(),
        }
    }

    /// Encode text for saving. `bom` is honoured where meaningful.
    pub fn encode(self, text: &str, bom: bool) -> Vec<u8> {
        match self {
            Encoding::Utf8 => {
                let mut out = Vec::with_capacity(text.len() + 3);
                if bom {
                    out.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
                }
                out.extend_from_slice(text.as_bytes());
                out
            }
            Encoding::Utf16Le | Encoding::Utf16Be => {
                let mut out = Vec::with_capacity(text.len() * 2 + 2);
                if bom {
                    match self {
                        Encoding::Utf16Le => out.extend_from_slice(&[0xFF, 0xFE]),
                        _ => out.extend_from_slice(&[0xFE, 0xFF]),
                    }
                }
                for u in text.encode_utf16() {
                    match self {
                        Encoding::Utf16Le => out.extend_from_slice(&u.to_le_bytes()),
                        _ => out.extend_from_slice(&u.to_be_bytes()),
                    }
                }
                out
            }
            Encoding::Latin1 => text
                .chars()
                .map(|c| if (c as u32) <= 0xFF { c as u8 } else { b'?' })
                .collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LineEnding {
    #[default]
    Lf,
    Crlf,
    Cr,
}

impl LineEnding {
    pub fn detect(text: &str) -> Self {
        LineEndingInfo::analyze(text).dominant()
    }

    /// Normalize any line ending to LF for the in-memory buffer (a
    /// mixed-ending file may contain all three styles regardless of
    /// the dominant one saved for later).
    pub fn normalize(self, text: &str) -> String {
        self.normalize_cow(text).into_owned()
    }

    /// Borrowed fast path for text that already has LF endings.
    pub fn normalize_cow(self, text: &str) -> std::borrow::Cow<'_, str> {
        if !text.contains('\r') {
            std::borrow::Cow::Borrowed(text)
        } else {
            std::borrow::Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
        }
    }

    /// Convert LF-normalized text back to this line ending.
    pub fn apply(self, text: &str) -> String {
        match self {
            LineEnding::Lf => text.to_string(),
            LineEnding::Crlf => text.replace('\n', "\r\n"),
            LineEnding::Cr => text.replace('\n', "\r"),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LineEnding::Lf => "LF",
            LineEnding::Crlf => "CRLF",
            LineEnding::Cr => "CR",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            LineEnding::Lf => "Unix (LF)",
            LineEnding::Crlf => "Windows (CRLF)",
            LineEnding::Cr => "Macintosh (CR)",
        }
    }
}

/// Counts of each line-ending style found in a text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineEndingInfo {
    pub lf: usize,
    pub crlf: usize,
    pub cr: usize,
}

impl LineEndingInfo {
    pub fn analyze(text: &str) -> Self {
        let crlf = text.matches("\r\n").count();
        let cr = text.matches('\r').count().saturating_sub(crlf);
        let lf = text.matches('\n').count().saturating_sub(crlf);
        Self { lf, crlf, cr }
    }

    /// More than one style present.
    pub fn is_mixed(&self) -> bool {
        [self.lf, self.crlf, self.cr]
            .iter()
            .filter(|n| **n > 0)
            .count()
            > 1
    }

    /// The most frequent style (ties prefer CRLF, then LF; a file
    /// with no line endings defaults to LF).
    pub fn dominant(&self) -> LineEnding {
        if self.crlf == 0 && self.lf == 0 && self.cr == 0 {
            return LineEnding::Lf;
        }
        if self.crlf >= self.lf && self.crlf >= self.cr {
            LineEnding::Crlf
        } else if self.lf >= self.cr {
            LineEnding::Lf
        } else {
            LineEnding::Cr
        }
    }

    pub fn total(&self) -> usize {
        self.lf + self.crlf + self.cr
    }
}

/// Simple document statistics (shown by the Statistics dialog).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextStats {
    pub lines: usize,
    pub words: usize,
    pub chars: usize,
    pub chars_no_spaces: usize,
}

/// Count lines (buffer semantics), words, chars and non-space chars.
pub fn text_stats(text: &str) -> TextStats {
    TextStats {
        lines: text.split('\n').count(),
        words: text.split_whitespace().count(),
        chars: text.chars().count(),
        chars_no_spaces: text.chars().filter(|c| !c.is_whitespace()).count(),
    }
}

/// Line-level extent of the last edit: view caches (word wrap) use it
/// to update only the affected rows instead of rescanning the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditSpan {
    /// First line touched.
    pub line: usize,
    /// Lines that existed in that range before the edit.
    pub old_lines: usize,
    /// Lines in that range after the edit.
    pub new_lines: usize,
}

/// End position of `text` when laid out starting at `start`.
pub fn advance(start: Pos, text: &str) -> Pos {
    let mut parts = text.split('\n').peekable();
    let mut line = start.line;
    let mut col = start.col;
    while let Some(part) = parts.next() {
        if parts.peek().is_some() {
            line += 1;
            col = 0;
        } else {
            col += char_len(part);
        }
    }
    Pos::new(line, col)
}

#[derive(Clone, Debug)]
pub(crate) struct Edit {
    pub(crate) start: Pos,
    pub(crate) removed: String,
    pub(crate) inserted: String,
}

#[derive(Clone, Debug)]
struct UndoStep {
    edits: Vec<Edit>,
    caret_before: Pos,
    anchor_before: Option<Pos>,
    caret_after: Pos,
    anchor_after: Option<Pos>,
    /// Dirty flag on either side of the step, so undoing back to the
    /// last saved state clears the "Modified" marker again.
    dirty_before: bool,
    dirty_after: bool,
    /// Secondary cursors before/after the edit: undo and redo restore
    /// the multi-cursor set instead of collapsing to one cursor.
    extras_before: Vec<crate::multicursor::Cursor>,
    extras_after: Vec<crate::multicursor::Cursor>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Movement {
    Left,
    Right,
    Up,
    Down,
    WordLeft,
    WordRight,
    Home,
    End,
    DocStart,
    DocEnd,
    PageUp,
    PageDown,
}

const UNDO_LIMIT: usize = 10_000;

pub struct Document {
    pub id: String,
    pub buffer: TextBuffer,
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub caret: Pos,
    pub anchor: Option<Pos>,
    pub line_ending: LineEnding,
    pub encoding: Encoding,
    pub bom: bool,
    /// Shown in the tab for untitled buffers.
    pub untitled_title: String,
    /// Monotonic edit counter (backup scheduling compares it).
    pub revision: u64,
    /// Edits are blocked (large-file preview).
    pub readonly: bool,
    /// Buffer content lives in a memory-mapped source (the file
    /// itself): saves to the same path must go via temp+rename,
    /// never truncate under the live mapping.
    pub mapped: bool,
    /// Set when the file on disk had mixed line endings at load.
    pub mixed_endings: Option<LineEndingInfo>,
    /// Preferred column kept by vertical movement.
    pub(crate) goal_col: Option<usize>,
    undo: Vec<UndoStep>,
    redo: Vec<UndoStep>,
    /// The last step can absorb the next contiguous typing/deleting.
    pub(crate) mergeable: bool,
    /// Secondary cursors (multi-cursor editing); the primary is
    /// `caret`/`anchor`.
    pub(crate) extra_cursors: Vec<crate::multicursor::Cursor>,
    /// Text searched for by repeated "add next occurrence".
    pub(crate) multi_pattern: Option<String>,
    /// Search resumes here after Ctrl+K Ctrl+D (skipped occurrence).
    pub(crate) multi_skip: Option<Pos>,
    /// Line span of the last edit: a splice range for the view caches
    /// (word wrap, lexer checkpoints). After undo/redo it describes the
    /// transition in the direction just applied (undo swaps old/new),
    /// so an undo deep in a large file invalidates only from its line.
    pub last_edit: Option<EditSpan>,
    /// Recent `(revision, span)` pairs so a view cache that missed
    /// several edits between two frames can still splice all of them.
    edit_history: std::collections::VecDeque<(u64, Option<EditSpan>)>,
    /// Secondary cursors captured before a multi-cursor edit, stored
    /// into its undo step (see `UndoStep::extras_before`).
    pub(crate) undo_extras: Vec<crate::multicursor::Cursor>,
}

impl Document {
    pub fn new_untitled(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            buffer: TextBuffer::new(),
            path: None,
            dirty: false,
            caret: Pos::default(),
            anchor: None,
            line_ending: LineEnding::Lf,
            encoding: Encoding::Utf8,
            bom: false,
            untitled_title: title.into(),
            revision: 0,
            readonly: false,
            mapped: false,
            mixed_endings: None,
            goal_col: None,
            undo: Vec::new(),
            redo: Vec::new(),
            mergeable: false,
            extra_cursors: Vec::new(),
            multi_pattern: None,
            multi_skip: None,
            last_edit: None,
            edit_history: std::collections::VecDeque::new(),
            undo_extras: Vec::new(),
        }
    }

    pub fn from_text(id: impl Into<String>, text: &str, path: Option<PathBuf>) -> Self {
        let le = LineEnding::detect(text);
        let mut doc = Self::new_untitled(id, "new");
        doc.buffer = TextBuffer::from_text(&le.normalize(text));
        doc.path = path;
        doc.line_ending = le;
        doc
    }

    pub fn open(id: impl Into<String>, path: &Path) -> io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let (encoding, bom) = Encoding::detect(&bytes);
        let text = encoding.decode(&bytes);
        let le = LineEnding::detect(&text);
        let info = LineEndingInfo::analyze(&text);
        let mut doc = Self::new_untitled(id, "new");
        doc.buffer = TextBuffer::from_text(&le.normalize(&text));
        doc.path = Some(path.to_path_buf());
        doc.line_ending = le;
        doc.encoding = encoding;
        doc.bom = bom;
        doc.mixed_endings = if info.is_mixed() { Some(info) } else { None };
        Ok(doc)
    }

    /// Open at most `max_bytes` of a (possibly huge) file as a
    /// read-only preview: constant memory, no accidental overwrite.
    pub fn open_preview(id: impl Into<String>, path: &Path, max_bytes: u64) -> io::Result<Self> {
        // Prefer a mapped view (no copy of the whole file); fall back
        // to a bounded read where mmap is unavailable.
        #[cfg(unix)]
        let bytes: Vec<u8> = {
            let map = crate::largefile::MappedFile::open(path)?;
            let n = (map.len() as u64).min(max_bytes) as usize;
            map[..n].to_vec()
        };
        #[cfg(not(unix))]
        let bytes: Vec<u8> = {
            use std::io::Read;
            let f = std::fs::File::open(path)?;
            let mut bytes = Vec::new();
            std::io::BufReader::new(f)
                .take(max_bytes)
                .read_to_end(&mut bytes)?;
            bytes
        };
        // Do not cut a UTF-8 sequence in half at the limit.
        let cut = match std::str::from_utf8(&bytes) {
            Ok(_) => bytes.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => bytes.len(),
        };
        let text = String::from_utf8_lossy(&bytes[..cut]).into_owned();
        let mut doc = Self::from_text(id, &text, Some(path.to_path_buf()));
        doc.readonly = true;
        Ok(doc)
    }

    /// Open a (possibly multi-gigabyte) file through a memory
    /// mapped source: bytes are never copied into RAM and edits
    /// append to the piece table, so huge files are editable with
    /// index+counts memory only. Plain UTF-8 with LF endings
    /// (validated over the whole mapping) maps directly; everything
    /// else (UTF-8 BOM/CRLF, UTF-16 LE/BE, Latin-1) maps through
    /// a transcoding source presenting LF-normalized UTF-8.
    pub fn open_mapped(id: impl Into<String>, path: &Path) -> io::Result<Self> {
        let map = crate::largefile::MappedFile::open(path)?;
        let prefix_len = map.len().min(64 * 1024);
        let prefix = &map[..prefix_len];
        let (prefix_enc, prefix_bom) = Encoding::detect(prefix);
        // A 64 KiB prefix cannot prove the whole mapping is valid UTF-8
        // with LF endings: invalid bytes or CRs later would corrupt
        // char offsets and line endings. Validate the full mapping in
        // one streaming pass (no copy) before taking the direct path.
        let full_utf8 = !matches!(prefix_enc, Encoding::Utf16Le | Encoding::Utf16Be)
            && std::str::from_utf8(&map).is_ok();
        let has_cr = full_utf8 && map.contains(&b'\r');
        let mut doc = Self::new_untitled(id, "new");
        doc.path = Some(path.to_path_buf());
        doc.mapped = true;
        if full_utf8 && !prefix_bom && !has_cr {
            doc.buffer = TextBuffer::from_source(std::sync::Arc::new(map));
            doc.line_ending = LineEnding::Lf;
            doc.encoding = Encoding::Utf8;
            doc.bom = false;
            doc.mixed_endings = None;
            Ok(doc)
        } else {
            // On invalid UTF-8, detect over the whole file so a
            // Latin-1 byte after the prefix matches Document::open.
            let (encoding, bom) = if full_utf8 {
                (Encoding::Utf8, prefix_bom)
            } else {
                Encoding::detect(&map)
            };
            // UTF-8 with BOM and/or CR endings, UTF-16, Latin-1:
            // present LF-normalized UTF-8 via transcoding.
            // (Mixed endings unify to the dominant style; the
            // counts below are over the whole file.)
            let kind = match encoding {
                Encoding::Utf16Le => crate::largefile::TranscodeKind::Utf16Le,
                Encoding::Utf16Be => crate::largefile::TranscodeKind::Utf16Be,
                Encoding::Latin1 => crate::largefile::TranscodeKind::Latin1,
                _ => crate::largefile::TranscodeKind::Utf8,
            };
            let src = crate::largefile::TranscodedSource::open(map, kind, bom);
            let info = LineEndingInfo {
                lf: src.lf as usize,
                crlf: src.crlf as usize,
                cr: src.cr as usize,
            };
            // Most frequent raw ending (ties CRLF then LF); mixed
            // files unify to this style on save.
            doc.line_ending = info.dominant();
            doc.encoding = encoding;
            doc.bom = bom;
            doc.mixed_endings = if info.is_mixed() { Some(info) } else { None };
            doc.buffer = TextBuffer::from_source(std::sync::Arc::new(src));
            Ok(doc)
        }
    }

    /// The byte source a mapped document presents for
    /// `encoding`/`bom`/`line_ending`: the raw mapping for plain
    /// UTF-8/LF, a transcoding source otherwise.
    fn mapped_source(
        map: crate::largefile::MappedFile,
        encoding: Encoding,
        bom: bool,
        line_ending: LineEnding,
    ) -> std::sync::Arc<dyn crate::piece_table::ByteSource> {
        if encoding == Encoding::Utf8 && !bom && line_ending == LineEnding::Lf {
            return std::sync::Arc::new(map);
        }
        let kind = match encoding {
            Encoding::Utf16Le => crate::largefile::TranscodeKind::Utf16Le,
            Encoding::Utf16Be => crate::largefile::TranscodeKind::Utf16Be,
            Encoding::Latin1 => crate::largefile::TranscodeKind::Latin1,
            Encoding::Utf8 => crate::largefile::TranscodeKind::Utf8,
        };
        std::sync::Arc::new(crate::largefile::TranscodedSource::open(map, kind, bom))
    }

    pub fn title(&self) -> String {
        match &self.path {
            Some(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string()),
            // Untitled buffers are titled by their first line of text
            // (Sublime does the same); the stored name is the fallback
            // while the buffer is empty.
            None => {
                let first = self.buffer.line(0);
                let t = first.trim_end();
                if t.is_empty() {
                    self.untitled_title.clone()
                } else {
                    t.chars().take(80).collect()
                }
            }
        }
    }

    pub fn text(&self) -> String {
        self.buffer.to_text()
    }

    pub fn text_with_line_ending(&self) -> String {
        self.line_ending.apply(&self.buffer.to_text())
    }

    /// Streaming statistics; safe on huge mapped files.
    pub fn stats(&self) -> TextStats {
        self.buffer.stats()
    }

    pub fn len_lines(&self) -> usize {
        self.buffer.line_count()
    }

    /// Write the buffer to `path` (or the current path), restoring
    /// line endings and BOM. Clears the dirty flag.
    pub fn save(&mut self) -> io::Result<()> {
        if self.readonly {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only large-file preview",
            ));
        }
        let Some(path) = self.path.clone() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "buffer has no file name",
            ));
        };
        self.save_to(&path)?;
        self.dirty = false;
        // A save is a boundary: later typing must not merge into a
        // step from before it (undo would then cross the saved state).
        self.mergeable = false;
        self.rebase_mapped();
        Ok(())
    }

    /// After a successful save the file on disk holds exactly the
    /// buffer text, but a mapped buffer's piece table still points
    /// at the pre-save inode (kept alive by the mapping). Re-map
    /// the new file (through the transcoding source its encoding
    /// needs) so the table's "original" is again the disk content
    /// — journal backups taken afterwards then replay against
    /// the right bytes.
    fn rebase_mapped(&mut self) {
        if !self.mapped {
            return;
        }
        if let Some(path) = self.path.clone() {
            if let Ok(map) = crate::largefile::MappedFile::open(&path) {
                // Identical text (the save just wrote it in this
                // encoding/ending), so caret/undo positions stay valid.
                let src = Self::mapped_source(map, self.encoding, self.bom, self.line_ending);
                self.buffer = TextBuffer::from_source(src);
                self.last_edit = None;
                return;
            }
        }
        self.mapped = false;
    }

    /// Write the buffer to `path` (current encoding and line endings)
    /// without changing this document's path or dirty flag - "Save a
    /// Copy".
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if self.readonly {
            // A bounded preview holds only the first bytes of the
            // file: writing it anywhere would silently truncate it.
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "read-only large-file preview",
            ));
        }
        // Write a sibling temp file and rename it over the target: a
        // failed or partial write must never destroy the previous
        // file. (A mapped document especially must not truncate its
        // own file under the live mapping - SIGBUS - but every save
        // benefits: a disk-full or a crash mid-write used to leave the
        // original truncated.) A symlink to a regular file is saved
        // atomically through its resolved target, keeping the link
        // itself; existing non-regular targets (FIFOs, devices, ...)
        // keep the direct write.
        let sym = std::fs::symlink_metadata(path);
        let followed = std::fs::metadata(path);
        let (replace_target, existing_md) = match (&sym, &followed) {
            (Ok(sm), Ok(md)) if sm.file_type().is_file() && md.file_type().is_file() => {
                (Some(path.to_path_buf()), Some(md.clone()))
            }
            (Ok(sm), Ok(md)) if sm.file_type().is_symlink() && md.file_type().is_file() => {
                match path.canonicalize() {
                    Ok(real) => (Some(real), Some(md.clone())),
                    Err(_) => (None, Some(md.clone())),
                }
            }
            (Err(e), _) if e.kind() == io::ErrorKind::NotFound => (Some(path.to_path_buf()), None),
            _ => (None, followed.ok()),
        };
        if let Some(target) = replace_target {
            match Self::open_save_temp(&target, existing_md.as_ref()) {
                Ok((tmp, file)) => {
                    let mut result = self.write_content(file);
                    if result.is_ok() {
                        if let Some(md) = &existing_md {
                            if let Err(e) = std::fs::set_permissions(&tmp, md.permissions()) {
                                result = Err(e);
                            }
                        }
                    }
                    if result.is_ok() {
                        if let Err(e) = std::fs::rename(&tmp, &target) {
                            result = Err(e);
                        }
                    }
                    if result.is_err() {
                        let _ = std::fs::remove_file(&tmp);
                    }
                    return result;
                }
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    // Read-only directory with a writable file: the
                    // atomic rename is impossible. Write in place,
                    // except over a mapped document's own file where
                    // truncating would fault the live mapping.
                    if self.mapped && self.same_file(path) {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        if self.mapped && self.same_file(path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "mapped file cannot be rewritten in place",
            ));
        }
        let file = std::fs::File::create(path)?;
        self.write_content(file)
    }

    /// Encode and write the buffer to `file` (see `save_to`).
    fn write_content(&self, file: std::fs::File) -> io::Result<()> {
        use std::io::Write as _;
        match self.encoding {
            Encoding::Utf8 => {
                // Stream piece by piece: a multi-GB document is never
                // materialized for a plain save.
                let mut w = std::io::BufWriter::new(file);
                if self.bom {
                    w.write_all(&[0xEF, 0xBB, 0xBF])?;
                }
                let nl: &[u8] = match self.line_ending {
                    LineEnding::Lf => b"\n",
                    LineEnding::Crlf => b"\r\n",
                    LineEnding::Cr => b"\r",
                };
                self.buffer.write_with_newline(&mut w, nl)?;
                w.flush()
            }
            Encoding::Utf16Le | Encoding::Utf16Be | Encoding::Latin1 if self.mapped => {
                // Stream line by line: a multi-GB transcoded document
                // is never materialized for a save either.
                let mut w = std::io::BufWriter::new(file);
                let enc = self.encoding;
                if self.bom {
                    let bom_bytes: &[u8] = match enc {
                        Encoding::Utf16Le => &[0xFF, 0xFE],
                        _ => &[0xFE, 0xFF],
                    };
                    w.write_all(bom_bytes)?;
                }
                let eol: &str = match self.line_ending {
                    LineEnding::Lf => "\n",
                    LineEnding::Crlf => "\r\n",
                    LineEnding::Cr => "\r",
                };
                let eol_bytes = enc.encode(eol, false);
                let n = self.buffer.line_count();
                for i in 0..n {
                    w.write_all(&enc.encode(&self.buffer.line(i), false))?;
                    if i + 1 < n {
                        w.write_all(&eol_bytes)?;
                    }
                }
                w.flush()
            }
            _ => {
                // Rare encodings (UTF-16/Latin-1): one materialization.
                let bytes = self
                    .encoding
                    .encode(&self.text_with_line_ending(), self.bom);
                let mut f = file;
                f.write_all(&bytes)
            }
        }
    }

    /// Exclusive atomic temp file next to `target` (same directory,
    /// O_EXCL so a pre-created symlink cannot redirect the write, and a
    /// unique per-process suffix so repeated saves never collide).
    fn open_save_temp(
        target: &Path,
        existing: Option<&std::fs::Metadata>,
    ) -> io::Result<(PathBuf, std::fs::File)> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = target.parent().unwrap_or_else(|| Path::new("."));
        let name = target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());
        let mut last = None;
        for _ in 0..1024 {
            let tmp = dir.join(format!(
                ".{name}.waypad-tmp-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
                let mode = match existing {
                    Some(md) => md.permissions().mode(),
                    None => 0o666,
                };
                opts.mode(mode);
            }
            match opts.open(&tmp) {
                Ok(f) => return Ok((tmp, f)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "temp files")))
    }

    /// Whether `path` resolves to the same file as this document's.
    fn same_file(&self, path: &Path) -> bool {
        let (Some(cur), Ok(target)) = (self.path.as_ref(), path.canonicalize()) else {
            return false;
        };
        cur.canonicalize().map(|c| c == target).unwrap_or(false)
    }

    /// Stream the buffer text (LF-normalized UTF-8) to a writer -
    /// used for backups so they never materialize the document.
    pub fn write_text_to(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        self.buffer.write_to(w)
    }

    /// Add-buffer size of a mapped document (what its journal
    /// backup would write).
    pub fn journal_add_len(&self) -> usize {
        self.buffer.journal_add_len()
    }

    /// Stream a journal backup of this mapped document's edits
    /// (piece list + add buffer): small no matter how large the
    /// underlying file is.
    pub fn write_journal_to(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        self.buffer.write_journal_to(w)
    }

    /// Replay a journal backup over this mapped document (opened
    /// fresh from its file). False when the journal was taken
    /// against different on-disk bytes.
    pub fn apply_journal(&mut self, bytes: &[u8]) -> bool {
        if !self.mapped {
            return false;
        }
        let ok = self.buffer.restore_journal(bytes);
        if ok {
            self.undo.clear();
            self.redo.clear();
            self.last_edit = None;
            self.mergeable = false;
        }
        ok
    }

    /// Re-read the file from disk, keeping the caret (clamped) and
    /// clearing undo/redo/selection. For read-only tabs this refreshes
    /// the content but keeps the read-only flag. A mapped document
    /// reopens through the mapping: it must never be pulled into RAM.
    pub fn reload(&mut self) -> io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "buffer has no file name",
            ));
        };
        if self.readonly {
            // A bounded preview must stay bounded on Revert instead of
            // pulling a huge file into RAM.
            let fresh = Self::open_preview(self.id.clone(), &path, 8 * 1024 * 1024)?;
            self.buffer = fresh.buffer;
            self.encoding = fresh.encoding;
            self.bom = fresh.bom;
            self.line_ending = fresh.line_ending;
            self.mixed_endings = fresh.mixed_endings;
        } else if self.mapped {
            let fresh = Self::open_mapped(self.id.clone(), &path)?;
            self.buffer = fresh.buffer;
            self.encoding = fresh.encoding;
            self.bom = fresh.bom;
            self.line_ending = fresh.line_ending;
            self.mixed_endings = fresh.mixed_endings;
        } else {
            let bytes = std::fs::read(&path)?;
            let (encoding, bom) = Encoding::detect(&bytes);
            let text = encoding.decode(&bytes);
            let le = LineEnding::detect(&text);
            let info = LineEndingInfo::analyze(&text);
            self.buffer = TextBuffer::from_text(&le.normalize(&text));
            self.encoding = encoding;
            self.bom = bom;
            self.line_ending = le;
            self.mixed_endings = if info.is_mixed() { Some(info) } else { None };
        }
        self.caret = self.buffer.clamp(self.caret);
        self.anchor = None;
        self.extra_cursors.clear();
        self.undo.clear();
        self.redo.clear();
        self.mergeable = false;
        self.dirty = false;
        self.revision += 1;
        self.note_span(None);
        Ok(())
    }

    pub fn save_as(&mut self, path: &Path) -> io::Result<()> {
        let previous = self.path.replace(path.to_path_buf());
        match self.save() {
            Ok(()) => Ok(()),
            Err(e) => {
                self.path = previous;
                Err(e)
            }
        }
    }

    /// Convert the stored line ending (marks the document modified;
    /// bytes are rewritten on save).
    pub fn set_line_ending(&mut self, le: LineEnding) {
        if self.readonly {
            return;
        }
        if self.line_ending != le {
            self.line_ending = le;
            self.mixed_endings = None;
            self.dirty = true;
            self.revision += 1;
        }
    }

    /// Re-encode the document (the text stays the same; bytes on disk
    /// change on the next save). UTF-16 gets a BOM, Latin-1 none.
    /// Returns false without changing anything if Latin-1 cannot
    /// represent the buffer's characters (saving would lose data).
    pub fn set_encoding(&mut self, enc: Encoding) -> bool {
        if self.readonly || self.encoding == enc {
            return false;
        }
        if enc == Encoding::Latin1 && self.buffer.has_non_latin1() {
            return false;
        }
        self.encoding = enc;
        self.bom = match enc {
            Encoding::Utf16Le | Encoding::Utf16Be => true,
            Encoding::Utf8 => self.bom,
            Encoding::Latin1 => false,
        };
        self.dirty = true;
        self.revision += 1;
        true
    }

    // ---- selection ----

    pub fn selection_range(&self) -> Option<(Pos, Pos)> {
        let a = self.anchor?;
        if a == self.caret {
            return None;
        }
        Some(if a < self.caret {
            (a, self.caret)
        } else {
            (self.caret, a)
        })
    }

    pub fn selected_text(&self) -> Option<String> {
        let (lo, hi) = self.selection_range()?;
        Some(self.buffer.slice(lo, hi))
    }

    pub fn select_all(&mut self) {
        self.anchor = Some(Pos::new(0, 0));
        self.caret = self.buffer.doc_end();
        self.goal_col = None;
        self.mergeable = false;
    }

    pub fn clear_selection(&mut self) {
        self.anchor = None;
    }

    pub fn select_word_at(&mut self, pos: Pos) {
        let (lo, hi) = self.buffer.word_span(pos);
        self.anchor = Some(lo);
        self.caret = hi;
        self.mergeable = false;
    }

    pub fn select_line_at(&mut self, pos: Pos) {
        let line = pos.line.min(self.buffer.line_count() - 1);
        self.anchor = Some(Pos::new(line, 0));
        self.caret = if line + 1 < self.buffer.line_count() {
            Pos::new(line + 1, 0)
        } else {
            self.buffer.line_end(line)
        };
        self.mergeable = false;
    }

    pub fn selected_line_count(&self) -> usize {
        match self.selection_range() {
            Some((lo, hi)) => {
                let mut n = hi.line - lo.line + 1;
                if hi.col == 0 && hi.line > lo.line {
                    n -= 1;
                }
                n.max(1)
            }
            None => 1,
        }
    }

    // ---- caret movement ----

    pub fn set_caret(&mut self, pos: Pos, select: bool) {
        if self.cursor_count() == 1 {
            self.multi_pattern = None;
        }
        let pos = self.buffer.clamp(pos);
        if select {
            if self.anchor.is_none() {
                self.anchor = Some(self.caret);
            }
        } else {
            self.anchor = None;
        }
        self.caret = pos;
        self.goal_col = None;
        self.mergeable = false;
    }

    /// One cursor's movement step, shared by the primary cursor
    /// and every secondary cursor (arrows move them all).
    fn step_pos(
        &self,
        caret: Pos,
        anchor: Option<Pos>,
        goal_in: Option<usize>,
        m: Movement,
        select: bool,
        page_lines: usize,
    ) -> (Pos, Option<Pos>, Option<usize>) {
        let old = caret;
        let sel = anchor
            .filter(|a| *a != caret)
            .map(|a| (a.min(caret), a.max(caret)));
        if !select {
            if let Some((lo, hi)) = sel {
                let collapsed = match m {
                    Movement::Left | Movement::WordLeft | Movement::Home | Movement::DocStart => lo,
                    Movement::Right | Movement::WordRight | Movement::End | Movement::DocEnd => hi,
                    _ => old,
                };
                if matches!(
                    m,
                    Movement::Left
                        | Movement::Right
                        | Movement::WordLeft
                        | Movement::WordRight
                        | Movement::Home
                        | Movement::End
                        | Movement::DocStart
                        | Movement::DocEnd
                ) {
                    return (collapsed, None, None);
                }
            }
        }
        let (next, goal_out) = self.step_move(old, goal_in, m, page_lines);
        let next_anchor = if select {
            Some(anchor.unwrap_or(old))
        } else {
            None
        };
        (next, next_anchor, goal_out)
    }

    /// The movement itself for one caret (no selection logic).
    fn step_move(
        &self,
        caret: Pos,
        goal_in: Option<usize>,
        m: Movement,
        page_lines: usize,
    ) -> (Pos, Option<usize>) {
        let line_len = self.buffer.line_len(caret.line);
        let mut goal = goal_in;
        let next = match m {
            Movement::Left => self.buffer.prev_pos(caret),
            Movement::Right => self.buffer.next_pos(caret),
            Movement::WordLeft => self.buffer.word_left(caret),
            Movement::WordRight => self.buffer.word_right(caret),
            Movement::Home => {
                let line = self.buffer.line(caret.line);
                let first = line.chars().position(|c| !c.is_whitespace()).unwrap_or(0);
                if caret.col == first {
                    Pos::new(caret.line, 0)
                } else {
                    Pos::new(caret.line, first)
                }
            }
            Movement::End => Pos::new(caret.line, line_len),
            Movement::DocStart => Pos::new(0, 0),
            Movement::DocEnd => self.buffer.doc_end(),
            Movement::Up | Movement::Down | Movement::PageUp | Movement::PageDown => {
                let g = goal_in.unwrap_or(caret.col);
                let delta: isize = match m {
                    Movement::Up => -1,
                    Movement::Down => 1,
                    Movement::PageUp => -(page_lines.max(1) as isize),
                    _ => page_lines.max(1) as isize,
                };
                let max_line = self.buffer.line_count() as isize - 1;
                let line = (caret.line as isize + delta).clamp(0, max_line) as usize;
                let col = g.min(self.buffer.line_len(line));
                goal = Some(g);
                Pos::new(line, col)
            }
        };
        if matches!(
            m,
            Movement::Up | Movement::Down | Movement::PageUp | Movement::PageDown
        ) {
            (next, goal)
        } else {
            (next, None)
        }
    }

    pub fn move_caret(&mut self, m: Movement, select: bool, page_lines: usize) {
        if self.cursor_count() == 1 {
            // Moving the only cursor starts a fresh Ctrl+D word
            // context (Sublime re-selects the word at the new spot).
            self.multi_pattern = None;
        }
        let (caret, anchor, goal) = self.step_pos(
            self.caret,
            self.anchor,
            self.goal_col,
            m,
            select,
            page_lines,
        );
        self.caret = caret;
        self.anchor = anchor;
        self.goal_col = goal;
        if !self.extra_cursors.is_empty() {
            let extras = std::mem::take(&mut self.extra_cursors);
            let mut seen = vec![self.caret];
            let mut kept = Vec::with_capacity(extras.len());
            for cur in extras {
                let (c, a, g) =
                    self.step_pos(cur.caret, cur.anchor, cur.goal, m, select, page_lines);
                if seen.contains(&c) {
                    continue;
                }
                seen.push(c);
                kept.push(crate::multicursor::Cursor {
                    caret: c,
                    anchor: a,
                    goal: g,
                });
            }
            self.extra_cursors = kept;
        }
        self.normalize_cursors();
        self.mergeable = false;
    }

    pub fn click_caret(&mut self, pos: Pos, select: bool) {
        self.set_caret(pos, select);
    }

    /// Preferred column kept by vertical movement.
    pub fn goal_col(&self) -> Option<usize> {
        self.goal_col
    }

    /// Set the preferred column (wrapped-line movement in the frontend
    /// computes its visual targets itself, but the goal must survive
    /// across short rows like it does for logical moves).
    pub fn set_goal_col(&mut self, goal: Option<usize>) {
        self.goal_col = goal;
    }

    // ---- editing ----

    pub fn insert(&mut self, text: &str) {
        if self.readonly {
            return;
        }
        if !text.is_empty() {
            // Inserted/clipboard text can carry CRLF or CR endings;
            // the buffer invariant is LF-normalized.
            let norm = LineEnding::Lf.normalize_cow(text);
            self.multi_pattern = None;
            self.edit_all(crate::multicursor::EditKind::Insert(&norm));
        }
    }

    pub fn delete_selection(&mut self) -> bool {
        if self.readonly {
            return false;
        }
        self.multi_pattern = None;
        self.edit_all(crate::multicursor::EditKind::DeleteSelection)
    }

    pub fn backspace(&mut self) -> bool {
        if self.readonly {
            return false;
        }
        self.multi_pattern = None;
        self.edit_all(crate::multicursor::EditKind::Backspace)
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.readonly {
            return false;
        }
        self.multi_pattern = None;
        self.edit_all(crate::multicursor::EditKind::DeleteForward)
    }

    /// Ctrl+Backspace: delete the selection or the word before every
    /// cursor.
    pub fn delete_word_back(&mut self) -> bool {
        if self.readonly {
            return false;
        }
        self.multi_pattern = None;
        self.edit_all(crate::multicursor::EditKind::DeleteWordBack)
    }

    /// Ctrl+Delete: delete the selection or the word after every
    /// cursor.
    pub fn delete_word_forward(&mut self) -> bool {
        if self.readonly {
            return false;
        }
        self.multi_pattern = None;
        self.edit_all(crate::multicursor::EditKind::DeleteWordForward)
    }

    /// Insert a newline keeping the current line's indentation.
    pub fn newline(&mut self) {
        if self.readonly {
            return;
        }
        let line = self.buffer.line(self.caret.line);
        let indent: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let indent = if self.caret.col < indent.chars().count() {
            String::new()
        } else {
            indent
        };
        let text = if indent.is_empty() {
            "\n".to_string()
        } else {
            format!("\n{indent}")
        };
        self.insert(&text);
        self.mergeable = false;
    }

    pub(crate) fn finish_edit(
        &mut self,
        caret_before: Pos,
        anchor_before: Option<Pos>,
        edits: Vec<Edit>,
    ) {
        if edits
            .iter()
            .all(|e| e.removed.is_empty() && e.inserted.is_empty())
        {
            return;
        }
        let extras_before = std::mem::take(&mut self.undo_extras);
        let dirty_before = self.dirty;
        self.dirty = true;
        self.revision += 1;
        self.goal_col = None;
        self.redo.clear();
        // Try to merge into the last step: contiguous typing or
        // backspacing keeps one undo unit. Merge only pure-insertion
        // with pure-insertion and pure-deletion with pure-deletion.
        if self.mergeable && edits.len() == 1 {
            if let Some(step) = self.undo.last_mut() {
                if let Some(last) = step.edits.last_mut() {
                    let e = &edits[0];
                    let last_insert = last.removed.is_empty() && !last.inserted.is_empty();
                    let e_insert = e.removed.is_empty() && !e.inserted.is_empty();
                    let last_delete = last.inserted.is_empty() && !last.removed.is_empty();
                    let e_delete = e.inserted.is_empty() && !e.removed.is_empty();
                    let merge =
                        (last_insert && e_insert && advance(last.start, &last.inserted) == e.start)
                            || (last_delete
                                && e_delete
                                && (advance(e.start, &e.removed) == last.start
                                    || e.start == last.start));
                    if merge {
                        if last_insert {
                            last.inserted.push_str(&e.inserted);
                        } else if e.start < last.start {
                            // Backspace: prepend.
                            last.start = e.start;
                            last.removed = format!("{}{}", e.removed, last.removed);
                        } else {
                            // Forward delete: append.
                            last.removed.push_str(&e.removed);
                        }
                        step.caret_after = self.caret;
                        step.anchor_after = self.anchor;
                        step.extras_after = self.extra_cursors.clone();
                        step.dirty_after = self.dirty;
                        // The merged step covers more than the first
                        // keystroke did: recompute the span, never keep
                        // a stale (too small) one.
                        let span = Self::span_of_step(step);
                        self.note_span(span);
                        self.mergeable = true;
                        return;
                    }
                }
            }
        }
        self.undo.push(UndoStep {
            edits,
            caret_before,
            anchor_before,
            caret_after: self.caret,
            anchor_after: self.anchor,
            dirty_before,
            dirty_after: self.dirty,
            extras_before,
            extras_after: self.extra_cursors.clone(),
        });
        if self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.mergeable = true;
        self.anchor = None;
        let span = self.undo.last().and_then(Self::span_of_step);
        self.note_span(span);
    }

    /// Refresh the last undo step's after-state. Operations that adjust
    /// the caret/selection after the primitive edit (line moves, case
    /// transforms) call this so redo restores the real post-op state.
    pub(crate) fn sync_last_undo_after(&mut self) {
        if let Some(step) = self.undo.last_mut() {
            step.caret_after = self.caret;
            step.anchor_after = self.anchor;
            step.extras_after = self.extra_cursors.clone();
            step.dirty_after = self.dirty;
        }
    }

    /// Record the span of the revision just entered (see `last_edit`).
    fn note_span(&mut self, span: Option<EditSpan>) {
        self.last_edit = span;
        self.edit_history.push_back((self.revision, span));
        while self.edit_history.len() > 64 {
            self.edit_history.pop_front();
        }
    }

    /// Edit spans of every revision after `since`, in order. `None`
    /// when the history cannot describe the change (too old, a reload,
    /// or a revision bump without a span): view caches rebuild then.
    pub fn spans_since(&self, since: u64) -> Option<Vec<EditSpan>> {
        if since == self.revision {
            return Some(Vec::new());
        }
        if since > self.revision {
            return None;
        }
        let pos = self.edit_history.iter().position(|(r, _)| *r > since)?;
        let mut out = Vec::new();
        let mut expect = since + 1;
        for &(r, span) in self.edit_history.iter().skip(pos) {
            if r != expect {
                return None;
            }
            out.push(span?);
            expect += 1;
        }
        if expect != self.revision + 1 {
            return None;
        }
        Some(out)
    }

    /// Line span covered by the edits of one undo step, or None when
    /// there is none. Describes old -> new (the edit's direction).
    fn span_of_step(step: &UndoStep) -> Option<EditSpan> {
        // `step.edits` are in back-to-front buffer order, so each edit's
        // `start` is an old-buffer line; only the *new* line positions
        // shift by the line delta of earlier (lower) edits.
        let mut old_lo = usize::MAX;
        let mut old_hi = 0usize;
        let mut new_lo = usize::MAX;
        let mut new_hi = 0usize;
        let mut delta: i64 = 0;
        for e in step.edits.iter().rev() {
            let removed = e.removed.matches('\n').count() as i64;
            let inserted = e.inserted.matches('\n').count() as i64;
            let old_start = e.start.line as i64;
            let new_start = old_start + delta;
            old_lo = old_lo.min(old_start.max(0) as usize);
            old_hi = old_hi.max((old_start + removed).max(0) as usize);
            new_lo = new_lo.min(new_start.max(0) as usize);
            new_hi = new_hi.max((new_start + inserted).max(0) as usize);
            delta += inserted - removed;
        }
        if old_lo == usize::MAX {
            return None;
        }
        let line = old_lo.min(new_lo);
        Some(EditSpan {
            line,
            old_lines: old_hi - old_lo + 1,
            new_lines: new_hi - new_lo + 1,
        })
    }

    pub fn undo(&mut self) -> bool {
        if self.readonly {
            return false;
        }
        let Some(step) = self.undo.pop() else {
            return false;
        };
        for e in step.edits.iter().rev() {
            let end = advance(e.start, &e.inserted);
            self.buffer.delete(e.start, end);
            self.buffer.insert(e.start, &e.removed);
        }
        self.caret = step.caret_before;
        self.anchor = step.anchor_before;
        self.extra_cursors = step.extras_before.clone();
        self.goal_col = None;
        self.mergeable = false;
        self.dirty = step.dirty_before;
        self.revision += 1;
        // The step's span in the undo direction (new -> old): the view
        // caches splice it instead of rebuilding from line 0.
        let span = Self::span_of_step(&step).map(|s| EditSpan {
            line: s.line,
            old_lines: s.new_lines,
            new_lines: s.old_lines,
        });
        self.note_span(span);
        self.redo.push(step);
        true
    }

    pub fn redo(&mut self) -> bool {
        if self.readonly {
            return false;
        }
        let Some(step) = self.redo.pop() else {
            return false;
        };
        for e in step.edits.iter() {
            let end = advance(e.start, &e.removed);
            self.buffer.delete(e.start, end);
            self.buffer.insert(e.start, &e.inserted);
        }
        self.caret = step.caret_after;
        self.anchor = step.anchor_after;
        self.extra_cursors = step.extras_after.clone();
        self.goal_col = None;
        self.mergeable = false;
        self.dirty = step.dirty_after;
        self.revision += 1;
        let span = Self::span_of_step(&step);
        self.note_span(span);
        self.undo.push(step);
        true
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Convenience for replacing an arbitrary range (find/replace).
    pub fn replace_range(&mut self, lo: Pos, hi: Pos, text: &str) {
        if self.readonly {
            return;
        }
        let lo = self.buffer.clamp(lo);
        let hi = self.buffer.clamp(hi);
        let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
        if lo == hi && text.is_empty() {
            return;
        }
        let norm = LineEnding::Lf.normalize_cow(text);
        let text = &norm;
        let start_off = self.buffer.offset(lo);
        let old_end_off = self.buffer.offset(hi);
        let extras_old = self.extra_cursors.clone();
        let extras_offsets: Vec<(usize, Option<usize>)> = extras_old
            .iter()
            .map(|c| {
                (
                    self.buffer.offset(c.caret),
                    c.anchor.map(|a| self.buffer.offset(a)),
                )
            })
            .collect();
        let caret_before = self.caret;
        let anchor_before = self.anchor;
        let mut edits = Vec::new();
        if lo < hi {
            let removed = self.buffer.delete(lo, hi);
            edits.push(Edit {
                start: lo,
                removed,
                inserted: String::new(),
            });
        }
        if !text.is_empty() {
            self.buffer.insert(lo, text);
            edits.push(Edit {
                start: lo,
                removed: String::new(),
                inserted: text.to_string(),
            });
        }
        let new_end_off = start_off + char_len(text);
        let map = |off: usize| -> usize {
            if off < start_off {
                off
            } else if off >= old_end_off {
                off - old_end_off + new_end_off
            } else {
                start_off
            }
        };
        self.extra_cursors = extras_offsets
            .into_iter()
            .map(|(caret, anchor)| crate::multicursor::Cursor {
                caret: self.buffer.pos_at(map(caret)),
                anchor: anchor.map(|a| self.buffer.pos_at(map(a))),
                goal: None,
            })
            .collect();
        let mut seen = std::collections::HashSet::new();
        let primary = self.buffer.pos_at(new_end_off);
        seen.insert(primary);
        self.extra_cursors.retain(|c| seen.insert(c.caret));
        self.undo_extras = extras_old;
        self.caret = primary;
        self.anchor = None;
        // A range replacement is its own undo action: never merge it
        // into preceding typing, and do not absorb subsequent typing.
        self.mergeable = false;
        self.finish_edit(caret_before, anchor_before, edits);
        self.mergeable = false;
    }

    // ---- line operations ----

    /// Duplicate the caret line below itself; the caret follows the copy.
    pub fn duplicate_line(&mut self) {
        if self.readonly {
            return;
        }
        let line = self.caret.line.min(self.buffer.line_count() - 1);
        let col = self.caret.col;
        let text = self.buffer.line(line).to_string();
        let end = self.buffer.line_end(line);
        self.replace_range(end, end, &format!("\n{text}"));
        let target = self
            .buffer
            .clamp(Pos::new(line + 1, col.min(self.buffer.line_len(line + 1))));
        self.caret = target;
        self.anchor = None;
        self.extra_cursors.retain(|c| c.caret != target);
        self.sync_last_undo_after();
        self.mergeable = false;
    }

    /// Delete the caret line (or every line touched by the selection).
    pub fn delete_lines(&mut self) {
        if self.readonly {
            return;
        }
        let last = self.buffer.line_count() - 1;
        let (start, end) = match self.selection_range() {
            Some((lo, hi)) => {
                // A selection ending at column 0 does not include that line.
                let end_line = if hi.col == 0 && hi.line > lo.line {
                    hi.line
                } else {
                    hi.line + 1
                };
                if end_line <= last {
                    (Pos::new(lo.line, 0), Pos::new(end_line, 0))
                } else if lo.line > 0 {
                    (
                        Pos::new(lo.line - 1, self.buffer.line_len(lo.line - 1)),
                        self.buffer.doc_end(),
                    )
                } else {
                    (Pos::new(0, 0), self.buffer.doc_end())
                }
            }
            None => {
                let line = self.caret.line.min(last);
                if line < last {
                    (Pos::new(line, 0), Pos::new(line + 1, 0))
                } else if line > 0 {
                    (
                        Pos::new(line - 1, self.buffer.line_len(line - 1)),
                        self.buffer.doc_end(),
                    )
                } else {
                    (Pos::new(0, 0), self.buffer.doc_end())
                }
            }
        };
        if start < end {
            self.replace_range(start, end, "");
        }
        let line = start.line.min(self.buffer.line_count() - 1);
        self.caret = Pos::new(line, 0);
        self.anchor = None;
        if start < end {
            self.sync_last_undo_after();
        }
        self.mergeable = false;
    }

    /// Move the caret line up or down by one.
    pub fn move_line(&mut self, up: bool) {
        if self.readonly {
            return;
        }
        let line = self.caret.line.min(self.buffer.line_count() - 1);
        let col = self.caret.col;
        let target = if up {
            line.checked_sub(1)
        } else if line + 1 < self.buffer.line_count() {
            Some(line + 1)
        } else {
            None
        };
        let Some(target) = target else { return };
        let (a, b) = (line.min(target), line.max(target));
        let a_text = self.buffer.line(a).to_string();
        let b_text = self.buffer.line(b).to_string();
        let lo = Pos::new(a, 0);
        let hi = self.buffer.line_end(b);
        self.replace_range(lo, hi, &format!("{b_text}\n{a_text}"));
        self.caret = Pos::new(target, col.min(self.buffer.line_len(target)));
        self.sync_last_undo_after();
        self.mergeable = false;
    }

    /// Ctrl+K Ctrl+K: delete the selection, or from the caret to the
    /// end of its line.
    pub fn delete_to_line_end(&mut self) {
        if self.readonly {
            return;
        }
        if let Some((lo, hi)) = self.selection_range() {
            self.replace_range(lo, hi, "");
            return;
        }
        let end = self.buffer.line_end(self.caret.line);
        if end > self.caret {
            self.replace_range(self.caret, end, "");
        }
    }

    /// Ctrl+K Ctrl+Backspace: delete the selection, or from the start
    /// of the line to the caret.
    pub fn delete_to_line_start(&mut self) {
        if self.readonly {
            return;
        }
        if let Some((lo, hi)) = self.selection_range() {
            self.replace_range(lo, hi, "");
            return;
        }
        let start = Pos::new(self.caret.line, 0);
        if start < self.caret {
            self.replace_range(start, self.caret, "");
        }
    }

    /// Lines touched by the selection (a selection ending at column
    /// 0 does not include that line), or the caret line.
    fn affected_lines(&self) -> (usize, usize) {
        match self.selection_range() {
            Some((lo, hi)) => {
                let hi_line = if hi.col == 0 && hi.line > lo.line {
                    hi.line - 1
                } else {
                    hi.line
                };
                (lo.line, hi_line)
            }
            None => (self.caret.line, self.caret.line),
        }
    }

    /// Comment or uncomment the affected lines with `prefix`
    /// ("//", "#", "--" depending on the language).
    pub fn toggle_comment(&mut self, prefix: &str) {
        if self.readonly || prefix.is_empty() {
            return;
        }
        let (lo, hi) = self.affected_lines();
        let plen = char_len(prefix);
        let all_commented = (lo..=hi).all(|l| {
            let t = self.buffer.line(l);
            let trimmed = t.trim_start();
            trimmed.is_empty() || trimmed.starts_with(prefix)
        });
        let caret_before = self.caret;
        let anchor_before = self.anchor;
        let mut changed = false;
        for line in (lo..=hi).rev() {
            let text = self.buffer.line(line).to_string();
            if text.trim().is_empty() {
                continue;
            }
            let indent = text.chars().take_while(|c| *c == ' ' || *c == '\t').count();
            if all_commented {
                let start = Pos::new(line, indent);
                let end = Pos::new(line, (indent + plen).min(char_len(&text)));
                self.replace_range(start, end, "");
                changed = true;
            } else {
                let at = Pos::new(line, indent);
                self.replace_range(at, at, prefix);
                changed = true;
            }
        }
        // Keep the selection over the same lines (columns shift by
        // the prefix length), so a second toggle reverses the first.
        let delta = if all_commented {
            -(plen as isize)
        } else {
            plen as isize
        };
        let adjust = |mut p: Pos, buf: &TextBuffer| {
            if p.line >= lo && p.line <= hi {
                p.col = (p.col as isize + delta).max(0) as usize;
            }
            p.col = p.col.min(buf.line_len(p.line));
            p
        };
        let caret = adjust(caret_before, &self.buffer);
        let anchor = anchor_before.map(|a| adjust(a, &self.buffer));
        self.caret = caret;
        self.anchor = anchor;
        if changed {
            self.sync_last_undo_after();
        }
        self.mergeable = false;
    }

    /// Indent every affected line by one tab stop (`tab_width`
    /// spaces), as Tab on a multi-line selection should.
    pub fn indent_lines(&mut self, tab_width: usize) {
        if self.readonly {
            return;
        }
        let tw = tab_width.max(1);
        let (lo, hi) = self.affected_lines();
        let caret = self.caret;
        let anchor = self.anchor;
        let mut changed = false;
        let pad = " ".repeat(tw);
        for line in (lo..=hi).rev() {
            if self.buffer.line(line).trim().is_empty() {
                continue;
            }
            let at = Pos::new(line, 0);
            self.replace_range(at, at, &pad);
            changed = true;
        }
        if changed {
            let adjust = |p: Pos, buf: &TextBuffer| {
                if p.line >= lo && p.line <= hi && !buf.line(p.line).trim().is_empty() {
                    Pos::new(p.line, p.col + tw).min(buf.line_end(p.line))
                } else {
                    p
                }
            };
            self.caret = adjust(caret, &self.buffer);
            self.anchor = anchor.map(|a| adjust(a, &self.buffer));
            self.sync_last_undo_after();
        }
        self.mergeable = false;
    }

    /// Remove up to one tab stop of leading whitespace from every
    /// affected line (Shift+Tab), keeping the caret near where it was.
    pub fn unindent_lines(&mut self, tab_width: usize) {
        if self.readonly {
            return;
        }
        let tw = tab_width.max(1);
        let (lo, hi) = self.affected_lines();
        let caret = self.caret;
        let anchor = self.anchor;
        let mut removed = vec![0usize; hi.saturating_sub(lo) + 1];
        let mut changed = false;
        for line in (lo..=hi).rev() {
            let text = self.buffer.line(line).to_string();
            let mut n = 0;
            for c in text.chars().take(tw) {
                match c {
                    ' ' => n += 1,
                    '\t' => {
                        n += 1;
                        break;
                    }
                    _ => break,
                }
            }
            if n > 0 {
                removed[line - lo] = n;
                self.replace_range(Pos::new(line, 0), Pos::new(line, n), "");
                changed = true;
            }
        }
        if changed {
            let adjust = |p: Pos| {
                let rem = if p.line >= lo && p.line <= hi {
                    removed.get(p.line - lo).copied().unwrap_or(0)
                } else {
                    0
                };
                self.buffer
                    .clamp(Pos::new(p.line, p.col.saturating_sub(rem)))
            };
            self.caret = adjust(caret);
            self.anchor = anchor.map(adjust);
            self.sync_last_undo_after();
        }
        self.mergeable = false;
    }

    /// Text for Ctrl+C: the selection, or the caret line (with its
    /// newline) when nothing is selected.
    pub fn text_for_clipboard(&self) -> String {
        if let Some(sel) = self.selected_text() {
            return sel;
        }
        let line = self.caret.line.min(self.buffer.line_count() - 1);
        let mut out = self.buffer.line(line).to_string();
        if line + 1 < self.buffer.line_count() {
            out.push('\n');
        }
        out
    }

    /// Ctrl+J: join the caret line with the next one (leading
    /// whitespace of the next line is trimmed, a space is added
    /// between non-empty content).
    pub fn join_lines(&mut self) {
        if self.readonly {
            return;
        }
        let line = self.caret.line;
        if line + 1 >= self.buffer.line_count() {
            return;
        }
        let end = self.buffer.line_end(line);
        let next = self.buffer.line(line + 1).to_string();
        let trimmed = next.trim_start();
        let lead = char_len(&next) - char_len(trimmed);
        let sep = if self.buffer.line(line).trim_end().is_empty() || trimmed.is_empty() {
            ""
        } else {
            " "
        };
        self.replace_range(end, Pos::new(line + 1, lead), sep);
        self.caret = Pos::new(line, end.col + char_len(sep));
        self.sync_last_undo_after();
        self.mergeable = false;
    }

    /// Remove whitespace-only lines.
    pub fn remove_empty_lines(&mut self) {
        if self.readonly {
            return;
        }
        let saved = self.caret;
        let anchor_saved = self.anchor;
        let extras_saved = self.extra_cursors.clone();
        let base_steps = self.undo.len();
        let mut changed = false;
        let mut line = self.buffer.line_count();
        while line > 0 {
            line -= 1;
            if line >= self.buffer.line_count() || self.buffer.line_count() <= 1 {
                continue;
            }
            if self.buffer.line(line).trim().is_empty() {
                self.anchor = None;
                self.caret = Pos::new(line, 0);
                self.delete_lines();
                changed = true;
            }
        }
        self.caret = self.buffer.clamp(saved);
        self.anchor = None;
        if changed {
            if let Some(step) = self.undo.get_mut(base_steps) {
                step.caret_before = saved;
                step.anchor_before = anchor_saved;
                step.extras_before = extras_saved;
            }
            self.sync_last_undo_after();
        }
        self.mergeable = false;
    }

    /// Remove repeated lines, keeping the first occurrence.
    pub fn remove_duplicate_lines(&mut self) {
        if self.readonly {
            return;
        }
        let saved = self.caret;
        let anchor_saved = self.anchor;
        let extras_saved = self.extra_cursors.clone();
        let base_steps = self.undo.len();
        // Decide in a forward pass (keeps the first), delete from the
        // end so line numbers stay valid.
        let mut seen = std::collections::HashSet::new();
        let mut doomed = Vec::new();
        for line in 0..self.buffer.line_count() {
            if !seen.insert(self.buffer.line(line).to_string()) {
                doomed.push(line);
            }
        }
        let changed = !doomed.is_empty();
        self.anchor = None;
        for line in doomed.into_iter().rev() {
            if line >= self.buffer.line_count() {
                continue;
            }
            self.caret = Pos::new(line, 0);
            self.delete_lines();
        }
        self.caret = self.buffer.clamp(saved);
        self.anchor = None;
        if changed {
            if let Some(step) = self.undo.get_mut(base_steps) {
                step.caret_before = saved;
                step.anchor_before = anchor_saved;
                step.extras_before = extras_saved;
            }
            self.sync_last_undo_after();
        }
        self.mergeable = false;
    }

    /// Lines touched by an operation: the selection's lines, or the
    /// whole document when there is no selection.
    fn op_lines(&self) -> (usize, usize) {
        match self.selection_range() {
            Some(_) => self.affected_lines(),
            None => (0, self.buffer.line_count().saturating_sub(1)),
        }
    }

    /// Convert leading indentation to spaces (`to_tabs = false`) or
    /// tabs, using `tab_width` columns per tab.
    pub fn convert_indentation(&mut self, tab_width: usize, to_tabs: bool) {
        if self.readonly {
            return;
        }
        let tw = tab_width.max(1);
        let (lo, hi) = self.op_lines();
        let caret = self.caret;
        let mut changed = false;
        for line in (lo..=hi).rev() {
            let text = self.buffer.line(line).to_string();
            let mut width = 0usize;
            let mut chars = 0usize;
            for c in text.chars() {
                match c {
                    ' ' => width += 1,
                    '\t' => width += tw - (width % tw),
                    _ => break,
                }
                chars += 1;
            }
            if chars == 0 {
                continue;
            }
            let desired = if to_tabs {
                "\t".repeat(width / tw) + &" ".repeat(width % tw)
            } else {
                " ".repeat(width)
            };
            if desired != text[..text.char_indices().nth(chars).map(|(b, _)| b).unwrap_or(0)] {
                self.replace_range(Pos::new(line, 0), Pos::new(line, chars), &desired);
                changed = true;
            }
        }
        self.caret = self.buffer.clamp(caret);
        self.anchor = None;
        if changed {
            self.sync_last_undo_after();
        }
        self.mergeable = false;
    }

    /// Sort the selected lines (or the whole document).
    pub fn sort_lines(&mut self, ascending: bool) {
        if self.readonly {
            return;
        }
        let (lo, hi) = match self.selection_range() {
            Some(_) => self.affected_lines(),
            None => (0, self.buffer.line_count().saturating_sub(1)),
        };
        if hi <= lo {
            return;
        }
        let mut lines: Vec<String> = (lo..=hi).map(|l| self.buffer.line(l).to_string()).collect();
        lines.sort();
        if !ascending {
            lines.reverse();
        }
        let text = lines.join("\n");
        self.replace_range(Pos::new(lo, 0), self.buffer.line_end(hi), &text);
        self.caret = Pos::new(lo, 0);
        self.anchor = None;
        self.sync_last_undo_after();
        self.mergeable = false;
    }

    /// Remove trailing spaces/tabs on every line.
    pub fn trim_trailing_whitespace(&mut self) {
        if self.readonly {
            return;
        }
        let caret = self.caret;
        let mut changed = false;
        for line in (0..self.buffer.line_count()).rev() {
            let text = self.buffer.line(line).to_string();
            let trimmed = text.trim_end();
            let n = char_len(trimmed);
            if n < char_len(&text) {
                self.replace_range(Pos::new(line, n), Pos::new(line, char_len(&text)), "");
                changed = true;
            }
        }
        self.caret = self.buffer.clamp(caret);
        self.anchor = None;
        if changed {
            self.sync_last_undo_after();
        }
        self.mergeable = false;
    }

    /// Upper-case / lower-case / invert-case the selection or the
    /// current word.
    pub fn transform_case(&mut self, mode: CaseMode) {
        if self.readonly {
            return;
        }
        let (lo, hi) = match self.selection_range() {
            Some(r) => r,
            None => self.buffer.word_span(self.caret),
        };
        if lo == hi {
            return;
        }
        let src = self.buffer.slice(lo, hi);
        let out: String = match mode {
            CaseMode::Upper => src.to_uppercase(),
            CaseMode::Lower => src.to_lowercase(),
            CaseMode::Swap => src
                .chars()
                .map(|c| {
                    if c.is_lowercase() {
                        c.to_uppercase().next().unwrap_or(c)
                    } else if c.is_uppercase() {
                        c.to_lowercase().next().unwrap_or(c)
                    } else {
                        c
                    }
                })
                .collect(),
        };
        self.replace_range(lo, hi, &out);
        self.anchor = Some(lo);
        self.caret = advance(lo, &out);
        self.sync_last_undo_after();
        self.mergeable = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseMode {
    Upper,
    Lower,
    Swap,
}

/// Byte-aware helper re-exported for frontends doing their own rendering.
pub fn col_to_byte(line: &str, col: usize) -> usize {
    byte_of(line, col)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Document {
        Document::from_text("t", text, None)
    }

    #[test]
    fn typing_and_undo_group() {
        let mut d = doc("ab");
        d.set_caret(Pos::new(0, 2), false);
        d.insert("c");
        d.insert("d");
        d.insert("e");
        assert_eq!(d.text(), "abcde");
        assert!(d.undo());
        assert_eq!(d.text(), "ab");
        assert!(d.redo());
        assert_eq!(d.text(), "abcde");
        d.undo();
        d.undo();
        assert_eq!(d.text(), "ab");
    }

    #[test]
    fn caret_move_breaks_group() {
        let mut d = doc("");
        d.insert("a");
        d.move_caret(Movement::Left, false, 10);
        d.insert("X");
        assert_eq!(d.text(), "Xa");
        d.undo();
        assert_eq!(d.text(), "a");
        d.undo();
        assert_eq!(d.text(), "");
    }

    #[test]
    fn backspace_group() {
        let mut d = doc("abcd");
        d.set_caret(Pos::new(0, 4), false);
        d.backspace();
        d.backspace();
        assert_eq!(d.text(), "ab");
        d.undo();
        assert_eq!(d.text(), "abcd");
    }

    #[test]
    fn selection_replace_is_one_step() {
        let mut d = doc("hello world");
        d.select_word_at(Pos::new(0, 7));
        d.insert("there");
        assert_eq!(d.text(), "hello there");
        d.undo();
        assert_eq!(d.text(), "hello world");
    }

    #[test]
    fn multiline_undo() {
        let mut d = doc("one\ntwo\nthree");
        d.set_caret(Pos::new(1, 2), false);
        d.newline();
        assert_eq!(d.text(), "one\ntw\no\nthree");
        d.undo();
        assert_eq!(d.text(), "one\ntwo\nthree");
        d.redo();
        assert_eq!(d.text(), "one\ntw\no\nthree");
    }

    #[test]
    fn line_ending_roundtrip() {
        let text = "a\r\nb\r\nc";
        let le = LineEnding::detect(text);
        assert_eq!(le, LineEnding::Crlf);
        let mut d = doc(text);
        assert_eq!(d.text(), "a\nb\nc");
        assert_eq!(d.text_with_line_ending(), text);
        d.set_caret(d.buffer.doc_end(), false);
        d.insert("!");
        assert_eq!(d.text_with_line_ending(), "a\r\nb\r\nc!");
        assert_eq!(le.apply(&d.text()), d.text_with_line_ending());
    }

    #[test]
    fn vertical_keeps_goal_column() {
        let mut d = doc("abcdef\nab\nabcdef");
        d.set_caret(Pos::new(0, 5), false);
        d.move_caret(Movement::Down, false, 10);
        assert_eq!(d.caret, Pos::new(1, 2));
        d.move_caret(Movement::Down, false, 10);
        assert_eq!(d.caret, Pos::new(2, 5));
    }

    #[test]
    fn smart_home() {
        let mut d = doc("    indented");
        d.set_caret(Pos::new(0, 8), false);
        d.move_caret(Movement::Home, false, 10);
        assert_eq!(d.caret, Pos::new(0, 4));
        d.move_caret(Movement::Home, false, 10);
        assert_eq!(d.caret, Pos::new(0, 0));
    }

    #[test]
    fn shift_selection_extend() {
        let mut d = doc("abcdef");
        d.set_caret(Pos::new(0, 2), false);
        d.move_caret(Movement::Right, true, 10);
        d.move_caret(Movement::Right, true, 10);
        assert_eq!(d.selection_range(), Some((Pos::new(0, 2), Pos::new(0, 4))));
        assert_eq!(d.selected_text().unwrap(), "cd");
        d.move_caret(Movement::Left, false, 10);
        assert_eq!(d.caret, Pos::new(0, 2));
        assert_eq!(d.selection_range(), None);
    }

    #[test]
    fn undo_restores_selection() {
        let mut d = doc("abcdef");
        d.set_caret(Pos::new(0, 1), false);
        d.move_caret(Movement::Right, true, 10);
        d.insert("X");
        assert_eq!(d.text(), "aXcdef");
        d.undo();
        assert_eq!(d.text(), "abcdef");
        assert_eq!(d.selection_range(), Some((Pos::new(0, 1), Pos::new(0, 2))));
    }

    #[test]
    fn line_ops_remap_secondary_cursors() {
        // Joining a line with a column selection must not leave a
        // secondary cursor past the new document end.
        let mut d = doc("aa\nbb\ncc");
        d.set_column_selection(Pos::new(0, 0), Pos::new(2, 0));
        d.set_caret(Pos::new(0, 1), false);
        d.join_lines();
        assert_eq!(d.text(), "aa bb\ncc");
        for c in d.all_cursors() {
            assert!(c.caret <= d.buffer.doc_end(), "{c:?}");
        }
        // Deleting the line under the primary cursor shifts the other
        // carets up and keeps them clamped.
        let mut d = doc("one\ntwo\nthree\nfour");
        d.set_caret(Pos::new(0, 0), false);
        d.add_cursor(Pos::new(2, 2), None);
        d.add_cursor(Pos::new(3, 1), None);
        d.delete_lines();
        assert_eq!(d.text(), "two\nthree\nfour");
        for c in d.all_cursors() {
            assert!(c.caret <= d.buffer.doc_end(), "{c:?}");
        }
        // Duplicating a line while secondary selections exist cannot
        // leave the primary caret out of bounds.
        let mut d = doc("aa\nbb\ncc");
        d.set_column_selection(Pos::new(0, 0), Pos::new(2, 2));
        d.duplicate_line();
        assert!(d.caret <= d.buffer.doc_end(), "{:?}", d.caret);
    }

    #[test]
    fn replace_range_sorts_and_remaps() {
        let mut d = doc("abcdef");
        d.add_cursor(Pos::new(0, 5), None);
        // Reversed bounds are normalized like TextBuffer::delete.
        d.replace_range(Pos::new(0, 4), Pos::new(0, 1), "X");
        assert_eq!(d.text(), "aXef");
        let mut carets = d.all_carets();
        carets.sort();
        assert_eq!(carets, vec![Pos::new(0, 2), Pos::new(0, 3)]);
        d.undo();
        assert_eq!(d.text(), "abcdef");
        let mut carets = d.all_carets();
        carets.sort();
        assert_eq!(carets, vec![Pos::new(0, 0), Pos::new(0, 5)]);
    }

    #[test]
    fn duplicate_line_op() {
        let mut d = doc("one\ntwo\nthree");
        d.set_caret(Pos::new(1, 1), false);
        d.duplicate_line();
        assert_eq!(d.text(), "one\ntwo\ntwo\nthree");
        assert_eq!(d.caret, Pos::new(2, 1));
        d.undo();
        assert_eq!(d.text(), "one\ntwo\nthree");
    }

    #[test]
    fn duplicate_last_line_without_newline() {
        let mut d = doc("a\nb");
        d.set_caret(Pos::new(1, 0), false);
        d.duplicate_line();
        assert_eq!(d.text(), "a\nb\nb");
        assert_eq!(d.caret.line, 2);
    }

    #[test]
    fn delete_line_op() {
        let mut d = doc("one\ntwo\nthree");
        d.set_caret(Pos::new(1, 2), false);
        d.delete_lines();
        assert_eq!(d.text(), "one\nthree");
        assert_eq!(d.caret, Pos::new(1, 0));
        d.delete_lines();
        assert_eq!(d.text(), "one");
        d.delete_lines();
        assert_eq!(d.text(), "");
        d.undo();
        assert_eq!(d.text(), "one");
    }

    #[test]
    fn delete_selected_lines() {
        let mut d = doc("a\nb\nc\nd");
        d.set_caret(Pos::new(1, 0), false);
        d.set_caret(Pos::new(2, 5), true);
        d.delete_lines();
        assert_eq!(d.text(), "a\nd");
    }

    #[test]
    fn move_line_op() {
        let mut d = doc("a\nb\nc");
        d.set_caret(Pos::new(1, 1), false);
        d.move_line(true);
        assert_eq!(d.text(), "b\na\nc");
        assert_eq!(d.caret, Pos::new(0, 1));
        d.move_line(false);
        assert_eq!(d.text(), "a\nb\nc");
        assert_eq!(d.caret, Pos::new(1, 1));
        // No-op at the edges.
        d.move_line(true);
        d.move_line(true);
        assert_eq!(d.text(), "b\na\nc");
    }

    #[test]
    fn edit_span_tracks_last_step() {
        use crate::document::EditSpan;
        let mut d = doc("one\ntwo\nthree");
        d.set_caret(Pos::new(1, 0), false);
        d.insert("X\nY");
        // One line replaced by two.
        assert_eq!(
            d.last_edit,
            Some(EditSpan {
                line: 1,
                old_lines: 1,
                new_lines: 2
            })
        );
        // Typing merges into the same step: the span still covers it.
        d.insert("Z");
        let span = d.last_edit.unwrap();
        assert_eq!(span.line, 1);
        assert_eq!(span.new_lines, 2);
        // Deleting a line.
        d.set_caret(Pos::new(0, 0), false);
        d.move_caret(Movement::Down, false, 10);
        d.delete_lines();
        // Removing line 1 ("XZ\n") merges it with line 2: the old
        // range covers two lines, the new one a single line.
        let span = d.last_edit.unwrap();
        assert_eq!(span.line, 1);
        assert_eq!(span.old_lines, 2);
        assert_eq!(span.new_lines, 1);
        // Undo reports the swapped span (the undo direction) so the
        // lexer/wrap caches splice instead of rebuilding from scratch.
        d.undo();
        let span = d.last_edit.unwrap();
        assert_eq!(span.line, 1);
        assert_eq!(span.old_lines, 1);
        assert_eq!(span.new_lines, 2);
    }

    #[test]
    fn reload_rereads_disk() {
        let dir = std::env::temp_dir().join(format!("waypad-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("r.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let mut d = Document::open("r", &path).unwrap();
        d.set_caret(Pos::new(1, 2), false);
        d.insert("CHANGED ");
        assert!(d.dirty);
        d.set_caret(Pos::new(1, 2), false);
        // External change on disk.
        std::fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
        d.reload().unwrap();
        assert_eq!(d.text(), "alpha\nbeta\ngamma\n");
        assert!(!d.dirty);
        assert!(!d.can_undo());
        assert_eq!(d.caret, Pos::new(1, 2)); // kept, clamped
                                             // A tab without a path cannot reload.
        let mut u = doc("x");
        assert!(u.reload().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_a_copy_keeps_state() {
        let dir = std::env::temp_dir().join(format!("waypad-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let orig = dir.join("orig.txt");
        let copy = dir.join("copy.txt");
        std::fs::write(&orig, "x").unwrap();
        let mut d = Document::open("c", &orig).unwrap();
        d.line_ending = LineEnding::Crlf;
        d.insert("ab\ncd");
        assert!(d.dirty);
        d.save_to(&copy).unwrap();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "ab\r\ncdx");
        // Original untouched, path/dirty unchanged.
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "x");
        assert_eq!(d.path.as_deref(), Some(orig.as_path()));
        assert!(d.dirty);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mixed_line_endings() {
        let info = LineEndingInfo::analyze("a\r\nb\nc\r\nd\re");
        assert_eq!(
            info,
            LineEndingInfo {
                lf: 1,
                crlf: 2,
                cr: 1
            }
        );
        assert!(info.is_mixed());
        assert_eq!(info.dominant(), LineEnding::Crlf);
        assert_eq!(info.total(), 4);
        let pure = LineEndingInfo::analyze("a\nb\nc");
        assert!(!pure.is_mixed());
        assert_eq!(pure.dominant(), LineEnding::Lf);
        let cr = LineEndingInfo::analyze("a\rb");
        assert_eq!(cr.dominant(), LineEnding::Cr);
        // Dominance counts all three styles (not just CRLF vs CR).
        assert_eq!(LineEndingInfo::default().dominant(), LineEnding::Lf);
        assert_eq!(
            LineEnding::detect("a\r\nb\nc\nd\n"),
            LineEnding::Lf,
            "mostly LF with one CRLF is LF"
        );
        assert_eq!(LineEnding::detect("a\nb\nc\r"), LineEnding::Lf);
        assert_eq!(LineEnding::detect("a\rb\rc\n"), LineEnding::Cr);
        // A document opened from a mixed file reports it and can convert.
        let dir = std::env::temp_dir().join(format!("waypad-mix-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.txt");
        std::fs::write(&path, "a\r\nb\nc\r\n").unwrap();
        let mut d = Document::open("m", &path).unwrap();
        assert!(d.mixed_endings.is_some());
        assert_eq!(d.line_ending, LineEnding::Crlf);
        d.set_line_ending(LineEnding::Lf);
        assert!(d.mixed_endings.is_none());
        assert!(d.dirty);
        d.save().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nb\nc\n");
        let d2 = Document::open("m2", &path).unwrap();
        assert!(d2.mixed_endings.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn text_statistics() {
        let st = text_stats("");
        assert_eq!(st.lines, 1);
        assert_eq!(
            st,
            TextStats {
                lines: 1,
                words: 0,
                chars: 0,
                chars_no_spaces: 0
            }
        );
        let st = text_stats("hello world\nsecond  line\n");
        assert_eq!(st.lines, 3);
        assert_eq!(st.words, 4);
        assert_eq!(st.chars, 25);
        assert_eq!(st.chars_no_spaces, 20);
        let st = text_stats("héllo");
        assert_eq!(st.chars, 5);
        assert_eq!(st.words, 1);
    }

    #[test]
    fn encoding_detection() {
        assert_eq!(Encoding::detect(b"hello"), (Encoding::Utf8, false));
        assert_eq!(
            Encoding::detect(&[0xEF, 0xBB, 0xBF, b'h']),
            (Encoding::Utf8, true)
        );
        assert_eq!(
            Encoding::detect(&[0xFF, 0xFE, b'h', 0]),
            (Encoding::Utf16Le, true)
        );
        assert_eq!(
            Encoding::detect(&[0xFE, 0xFF, 0, b'h']),
            (Encoding::Utf16Be, true)
        );
        // BOM-less UTF-16 LE ("hi" = 68 00 69 00).
        assert_eq!(
            Encoding::detect(&[b'h', 0, b'i', 0]),
            (Encoding::Utf16Le, false)
        );
        // Invalid UTF-8 falls back to Latin-1.
        assert_eq!(Encoding::detect(&[0xE9]), (Encoding::Latin1, false));
    }

    #[test]
    fn encoding_roundtrips() {
        let text = "héllo → wörld\n";
        for enc in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
            let bytes = enc.encode(text, true);
            assert_eq!(enc.decode(&bytes), text, "{enc:?}");
        }
        let latin = Encoding::Latin1.encode("héllo", false);
        assert_eq!(latin, vec![b'h', 0xE9, b'l', b'l', b'o']);
        assert_eq!(Encoding::Latin1.decode(&latin), "héllo");
        // Non-Latin-1 chars degrade to '?'.
        assert_eq!(Encoding::Latin1.encode("→", false), vec![b'?']);
    }

    #[test]
    fn save_streams_with_line_endings() {
        let dir = std::env::temp_dir().join(format!("waypad-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.txt");
        let mut d = Document::from_text("t", "a\nb\nc", None);
        d.line_ending = LineEnding::Crlf;
        d.path = Some(path.clone());
        d.save().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\r\nb\r\nc");
        // Backups stream the LF-normalized text.
        let mut out: Vec<u8> = Vec::new();
        d.write_text_to(&mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "a\nb\nc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn mapped_save_through_symlink_keeps_link_and_does_not_truncate_mapping() {
        let dir = std::env::temp_dir().join(format!("waypad-map-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.txt");
        std::fs::write(&real, "one\ntwo\nthree\n").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut doc = Document::open_mapped("m", &link).unwrap();
        doc.set_caret(Pos::new(1, 0), false);
        doc.insert("X");
        doc.save().unwrap();
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            "one\nXtwo\nthree\n"
        );
        assert_eq!(doc.text(), "one\nXtwo\nthree\n");
        assert!(doc.mapped);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_save_as_keeps_path_and_dirty() {
        let dir = std::env::temp_dir().join(format!("waypad-saveas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let orig = dir.join("orig.txt");
        std::fs::write(&orig, "old").unwrap();
        let mut d = Document::open("d", &orig).unwrap();
        d.insert("new ");
        assert!(d.dirty);
        // Saving over a directory fails; the original target/path and
        // dirty flag must survive so a retry or normal Ctrl+S works.
        let bad = dir.join("subdir");
        std::fs::create_dir_all(&bad).unwrap();
        assert!(d.save_as(&bad).is_err());
        assert_eq!(d.path.as_deref(), Some(orig.as_path()));
        assert!(d.dirty);
        assert_eq!(std::fs::read_to_string(&orig).unwrap(), "old");
        let good = dir.join("good.txt");
        d.save_as(&good).unwrap();
        assert_eq!(d.path.as_deref(), Some(good.as_path()));
        assert!(!d.dirty);
        assert_eq!(std::fs::read_to_string(&good).unwrap(), "new old");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn noop_replace_range_leaves_no_undo_step_or_dirty() {
        let mut d = doc("abc");
        let rev = d.revision;
        d.replace_range(Pos::new(0, 1), Pos::new(0, 1), "");
        assert!(!d.dirty);
        assert!(!d.can_undo());
        assert_eq!(d.revision, rev);
        // Reversed bounds delete the sorted range.
        d.replace_range(Pos::new(0, 3), Pos::new(0, 1), "X");
        assert_eq!(d.text(), "aX");
        assert!(d.undo());
        assert_eq!(d.text(), "abc");
    }

    #[test]
    fn save_is_atomic_and_keeps_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("waypad-atomic-save-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("perm.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut d = doc("");
        d.path = Some(path.clone());
        d.insert("new content");
        d.save().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new content");
        // The rename must not widen the file to the umask default.
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "save keeps the original permissions");
        // The temp sibling is gone after a successful save.
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains("waypad-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp left behind: {leftovers:?}");
        // Saving through a symlink writes the target and keeps the link
        // (a rename would have replaced the link with a regular file).
        let real = dir.join("real.txt");
        std::fs::write(&real, "a").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut d = doc("");
        d.path = Some(link.clone());
        d.insert("b");
        d.save().unwrap();
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "b");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spans_since_lists_every_step_or_none() {
        let mut d = doc("a\nb\nc\nd");
        let rev = d.revision;
        assert_eq!(d.spans_since(rev), Some(vec![]));
        d.set_caret(Pos::new(2, 0), false);
        d.delete_lines();
        d.set_caret(Pos::new(0, 0), false);
        d.insert("X");
        // Two separate steps between two observations.
        let spans = d.spans_since(rev).expect("history covers both edits");
        assert_eq!(spans.len(), 2);
        // A reload has no span: a cache must rebuild.
        d.revision += 1;
        assert_eq!(d.spans_since(rev), None);
    }

    #[test]
    fn multi_cursor_span_covers_all_edited_lines() {
        let mut d = doc(&(0..=12)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n"));
        let rev = d.revision;
        d.set_caret(Pos::new(0, 0), false);
        d.add_cursor(Pos::new(10, 0), None);
        d.insert("\n");
        let spans = d.spans_since(rev).expect("history covers the edit");
        assert_eq!(spans.len(), 1);
        // Both cursors' lines (0 and 10) are affected, and the two
        // inserted newlines grow the range by two lines.
        assert_eq!(spans[0].line, 0);
        assert_eq!(spans[0].old_lines, 11);
        assert_eq!(spans[0].new_lines, 13);
    }

    #[test]
    fn undo_back_to_the_saved_state_is_clean() {
        let dir = std::env::temp_dir().join(format!("waypad-undodirty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("d.txt");
        let mut d = doc("base");
        d.path = Some(path);
        d.save().unwrap();
        d.insert("X");
        assert!(d.dirty);
        d.save().unwrap();
        assert!(!d.dirty);
        d.insert("Y");
        assert!(d.dirty);
        d.undo();
        assert!(!d.dirty, "undo back to the saved text clears Modified");
        d.redo();
        assert!(d.dirty, "redo re-applies the change");
        d.undo();
        d.undo();
        assert!(!d.dirty);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn untitled_title_follows_the_first_line() {
        let mut d = Document::from_text("t", "", None);
        assert_eq!(d.title(), "new", "empty buffer keeps the stored name");
        d.insert("hello world\nsecond line");
        assert_eq!(d.title(), "hello world");
        // Edits on later lines do not change the title.
        d.insert("!");
        assert_eq!(d.title(), "hello world");
        // Editing the first line does.
        d.set_caret(Pos::new(0, 5), false);
        d.insert(" there");
        assert_eq!(d.title(), "hello there world");
        // A file path always wins over the text.
        d.path = Some(std::path::PathBuf::from("/tmp/x.rs"));
        assert_eq!(d.title(), "x.rs");
    }

    #[test]
    fn preview_is_limited_and_readonly() {
        let dir = std::env::temp_dir().join(format!("waypad-prev-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.log");
        std::fs::write(&path, "0123456789\nsecond line\n").unwrap();
        let mut doc = Document::open_preview("p", &path, 11).unwrap();
        assert!(doc.readonly);
        assert_eq!(doc.text(), "0123456789\n");
        assert_eq!(doc.path.as_deref(), Some(path.as_path()));
        assert!(doc.save().is_err(), "preview must never overwrite");
        assert!(
            doc.save_to(&dir.join("copy.txt")).is_err(),
            "not even a copy: the preview holds only the first bytes"
        );
        doc.set_caret(Pos::new(1, 0), false);
        assert_eq!(doc.caret, Pos::new(1, 0));
        let before = doc.text();
        doc.insert("X");
        doc.backspace();
        doc.delete_forward();
        doc.delete_word_back();
        doc.delete_word_forward();
        doc.delete_selection();
        doc.newline();
        doc.duplicate_line();
        doc.delete_lines();
        doc.move_line(true);
        doc.delete_to_line_end();
        doc.delete_to_line_start();
        doc.toggle_comment("//");
        doc.indent_lines(2);
        doc.unindent_lines(2);
        doc.join_lines();
        doc.remove_empty_lines();
        doc.remove_duplicate_lines();
        doc.convert_indentation(2, true);
        doc.sort_lines(true);
        doc.trim_trailing_whitespace();
        doc.transform_case(CaseMode::Upper);
        doc.paste_multi("x\ny");
        doc.replace_range(Pos::new(0, 0), Pos::new(0, 1), "Z");
        doc.set_line_ending(LineEnding::Crlf);
        doc.set_encoding(Encoding::Utf16Le);
        assert!(!doc.undo());
        assert!(!doc.redo());
        assert_eq!(doc.text(), before, "readonly preview must reject edits");
        assert_eq!(doc.line_ending, LineEnding::Lf);
        assert_eq!(doc.encoding, Encoding::Utf8);
        assert!(!doc.dirty);
        // Revert refreshes a preview but keeps it bounded/read-only.
        std::fs::write(&path, "new preview text\n").unwrap();
        doc.reload().unwrap();
        assert!(doc.readonly);
        assert_eq!(doc.text(), "new preview text\n");
        assert!(doc.save().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_mapped_edits_and_saves_roundtrip() {
        let dir = std::env::temp_dir().join(format!("waypad-mapped-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("m.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let mut doc = Document::open_mapped("m", &path).unwrap();
        assert!(!doc.readonly);
        assert_eq!(doc.text(), "one\ntwo\nthree\n");
        doc.set_caret(Pos::new(1, 1), false);
        doc.insert("X");
        assert_eq!(doc.text(), "one\ntXwo\nthree\n");
        // The mapped original is untouched until save.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\nthree\n");
        doc.save().unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "one\ntXwo\nthree\n"
        );
        assert!(!doc.dirty);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mapped_reload_reopens_through_the_mapping() {
        let dir = std::env::temp_dir().join(format!("waypad-mapped-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("r.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();
        let mut doc = Document::open_mapped("m", &path).unwrap();
        doc.set_caret(Pos::new(1, 2), false);
        // External change, then Revert.
        std::fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();
        doc.reload().unwrap();
        assert!(doc.mapped, "reload keeps the mapped mode");
        assert_eq!(doc.text(), "alpha\nbeta\ngamma\n");
        assert_eq!(doc.caret, Pos::new(1, 2), "caret kept, clamped");
        assert!(!doc.dirty && !doc.can_undo());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mapped_journal_survives_edits_and_save_rebase() {
        let dir =
            std::env::temp_dir().join(format!("waypad-mapped-journal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("j.txt");
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();
        let mut doc = Document::open_mapped("j", &path).unwrap();
        doc.set_caret(Pos::new(1, 0), false);
        doc.insert("X\n");
        doc.delete_selection();
        doc.set_caret(Pos::new(0, 3), false);
        doc.insert("!");
        let edited = doc.text();
        // Journal replay over a fresh mapped open.
        let mut journal = Vec::new();
        doc.write_journal_to(&mut journal).unwrap();
        let mut restored = Document::open_mapped("j2", &path).unwrap();
        assert!(restored.apply_journal(&journal));
        assert_eq!(restored.text(), edited);
        // Save rebases the mapped source onto the new file: a
        // journal of post-save edits still replays correctly.
        doc.save().unwrap();
        assert!(doc.mapped, "plain LF/UTF-8 save keeps the mapped mode");
        doc.set_caret(Pos::new(0, 0), false);
        doc.insert(">>");
        let edited2 = doc.text();
        let mut journal2 = Vec::new();
        doc.write_journal_to(&mut journal2).unwrap();
        let mut restored2 = Document::open_mapped("j3", &path).unwrap();
        assert!(
            restored2.apply_journal(&journal2),
            "post-save journal replays over the saved file"
        );
        assert_eq!(restored2.text(), edited2);
        // External change to the file invalidates the journal.
        std::fs::write(&path, "externally changed\n").unwrap();
        let mut restored3 = Document::open_mapped("j4", &path).unwrap();
        assert!(!restored3.apply_journal(&journal2));
        assert_eq!(restored3.text(), "externally changed\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_mapped_accepts_bom_crlf_and_latin1() {
        let dir = std::env::temp_dir().join(format!("waypad-mapped-acc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // UTF-8 CRLF (no BOM): normalized presentation, CRLF kept as the ending.
        let crlf = dir.join("crlf.txt");
        std::fs::write(&crlf, b"one\r\ntwo\r\n").unwrap();
        let doc = Document::open_mapped("m", &crlf).unwrap();
        assert!(doc.mapped && !doc.readonly);
        assert_eq!(doc.encoding, Encoding::Utf8);
        assert!(!doc.bom);
        assert_eq!(doc.line_ending, LineEnding::Crlf);
        assert_eq!(doc.text(), "one\ntwo\n");
        // UTF-8 BOM + LF.
        let bom = dir.join("bom.txt");
        std::fs::write(&bom, b"\xEF\xBB\xBFhello\n").unwrap();
        let doc = Document::open_mapped("m", &bom).unwrap();
        assert!(doc.mapped && doc.bom);
        assert_eq!(doc.text(), "hello\n");
        // Latin-1 with CRLF: bytes >= 0x80 become chars, endings normalize.
        let lat = dir.join("lat.txt");
        std::fs::write(&lat, b"caf\xE9\r\nplain\r\n").unwrap();
        let doc = Document::open_mapped("m", &lat).unwrap();
        assert!(doc.mapped);
        assert_eq!(doc.encoding, Encoding::Latin1);
        assert_eq!(doc.line_ending, LineEnding::Crlf);
        assert_eq!(doc.text(), "caf\u{E9}\nplain\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_mapped_latin1_and_bom_crlf_save_round_trip() {
        let dir = std::env::temp_dir().join(format!("waypad-mapped-lat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Latin-1: edit, save (bytes round-trip), journal replay.
        let lat = dir.join("l.txt");
        std::fs::write(&lat, b"caf\xE9\r\nsecond\r\n").unwrap();
        let mut doc = Document::open_mapped("l", &lat).unwrap();
        doc.set_caret(Pos::new(1, 0), false);
        doc.insert("X");
        doc.save().unwrap();
        assert_eq!(std::fs::read(&lat).unwrap(), b"caf\xE9\r\nXsecond\r\n");
        assert!(doc.mapped, "Latin-1 save rebases onto a transcoded source");
        doc.set_caret(Pos::new(0, 0), false);
        doc.insert(">");
        let edited = doc.text();
        let mut journal = Vec::new();
        doc.write_journal_to(&mut journal).unwrap();
        let mut restored = Document::open_mapped("l2", &lat).unwrap();
        assert!(restored.apply_journal(&journal));
        assert_eq!(restored.text(), edited);
        // UTF-8 BOM + CRLF: save restores BOM and CRLF bytes.
        let bc = dir.join("bc.txt");
        std::fs::write(&bc, b"\xEF\xBB\xBFa\r\nb\r\n").unwrap();
        let mut doc = Document::open_mapped("bc", &bc).unwrap();
        assert_eq!(doc.text(), "a\nb\n");
        doc.set_caret(Pos::new(1, 0), false);
        doc.insert("Y");
        doc.save().unwrap();
        assert_eq!(std::fs::read(&bc).unwrap(), b"\xEF\xBB\xBFa\r\nYb\r\n");
        assert!(doc.mapped);
        assert_eq!(doc.text(), "a\nYb\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_mapped_utf16_edits_saves_and_journals() {
        let dir = std::env::temp_dir().join(format!("waypad-mapped-u16-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("u.txt");
        std::fs::write(
            &path,
            Encoding::Utf16Le.encode("one\r\ntwo\r\n\u{1F600}smile\r\n", true),
        )
        .unwrap();
        let mut doc = Document::open_mapped("u", &path).unwrap();
        assert_eq!(doc.text(), "one\ntwo\n\u{1F600}smile\n");
        doc.set_caret(Pos::new(1, 0), false);
        doc.insert("X\n");
        let edited = doc.text();
        doc.save().unwrap();
        // Saved bytes are UTF-16LE with BOM and CRLF endings.
        assert_eq!(
            std::fs::read(&path).unwrap(),
            Encoding::Utf16Le.encode("one\r\nX\r\ntwo\r\n\u{1F600}smile\r\n", true)
        );
        assert!(doc.mapped, "save rebases onto the new UTF-16 file");
        assert_eq!(doc.text(), edited);
        // Post-save edit + journal replay over a fresh mapped open.
        doc.set_caret(Pos::new(0, 0), false);
        doc.insert(">>");
        let edited2 = doc.text();
        let mut journal = Vec::new();
        doc.write_journal_to(&mut journal).unwrap();
        let mut restored = Document::open_mapped("u2", &path).unwrap();
        assert!(restored.apply_journal(&journal));
        assert_eq!(restored.text(), edited2);
        // Big-endian without BOM.
        let be = dir.join("be.txt");
        std::fs::write(&be, Encoding::Utf16Be.encode("a\r\nb", false)).unwrap();
        let doc = Document::open_mapped("be", &be).unwrap();
        assert_eq!(doc.encoding, Encoding::Utf16Be);
        assert!(!doc.bom);
        assert_eq!(doc.text(), "a\nb");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transcoded_source_byte_kinds_match_decoded_bytes() {
        use crate::piece_table::ByteSource as _;
        let dir = std::env::temp_dir().join(format!("waypad-u16src-byte-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // UTF-8 with BOM and mixed endings: presentation normalizes all.
        let p1 = dir.join("u8.txt");
        std::fs::write(&p1, b"\xEF\xBB\xBFa\r\nb\rc\n").unwrap();
        let src = crate::largefile::TranscodedSource::open(
            crate::largefile::MappedFile::open(&p1).unwrap(),
            crate::largefile::TranscodeKind::Utf8,
            true,
        );
        assert_eq!(&*src.slice(0, src.len()), b"a\nb\nc\n");
        assert_eq!((src.lf, src.crlf, src.cr), (1, 1, 1));
        // Latin-1: byte -> char, CRLF collapses.
        let p2 = dir.join("l1.txt");
        std::fs::write(&p2, b"\xE9\xFF\r\nx").unwrap();
        let src = crate::largefile::TranscodedSource::open(
            crate::largefile::MappedFile::open(&p2).unwrap(),
            crate::largefile::TranscodeKind::Latin1,
            false,
        );
        assert_eq!(&*src.slice(0, src.len()), "éÿ\nx".as_bytes());
        assert_eq!((src.lf, src.crlf, src.cr), (0, 1, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn utf16_source_slices_match_decoded_bytes() {
        use crate::piece_table::ByteSource as _;
        let dir = std::env::temp_dir().join(format!("waypad-u16src-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.txt");
        // 'a', lone high surrogate, 'b', lone low surrogate, CR, 'c', LF.
        let mut bytes = vec![0xFF, 0xFE];
        for u in [0x0061u16, 0xD83D, 0x0062, 0xDE00, 0x000D, 0x0063, 0x000A] {
            bytes.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(&path, &bytes).unwrap();
        let expected = "a\u{FFFD}b\u{FFFD}\nc\n";
        let src = crate::largefile::TranscodedSource::open(
            crate::largefile::MappedFile::open(&path).unwrap(),
            crate::largefile::TranscodeKind::Utf16Le,
            true,
        );
        assert_eq!(src.len(), expected.len());
        assert_eq!((src.lf, src.crlf, src.cr), (1, 0, 1));
        let exp = expected.as_bytes();
        for (a, b) in [
            (0, 1),
            (1, 4),
            (0, exp.len()),
            (4, 6),
            (6, exp.len()),
            (3, 3),
        ] {
            assert_eq!(&*src.slice(a, b), &exp[a..b], "slice {a}..{b}");
        }
        // Sequential windows (the scan pattern) agree too.
        let mut joined = Vec::new();
        let mut at = 0;
        while at < exp.len() {
            let end = (at + 3).min(exp.len());
            joined.extend_from_slice(&src.slice(at, end));
            at = end;
        }
        assert_eq!(joined, exp);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Multi-GB editable mapped open on tmpfs (reuses the 1 GiB
    /// file from the largefile perf test, generating it if absent).
    #[test]
    #[ignore]
    fn open_mapped_big_file_on_tmpfs() {
        use std::io::Write;
        let path = std::env::temp_dir().join("waypad-big1g.txt");
        let want = 1u64 << 30;
        let have = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if have < want {
            let mut f = std::fs::File::create(&path).unwrap();
            let mut w = std::io::BufWriter::new(&mut f);
            let mut n = 0u64;
            let mut i = 0u64;
            while n < want {
                let line = format!("line {i} {}\n", "x".repeat(60));
                w.write_all(line.as_bytes()).unwrap();
                n += line.len() as u64;
                i += 1;
            }
            w.flush().unwrap();
        }
        let t = std::time::Instant::now();
        let mut doc = Document::open_mapped("big", &path).unwrap();
        let open_dt = t.elapsed();
        let lines = doc.len_lines();
        assert!(lines > 14_000_000, "lines {lines}");
        assert_eq!(
            doc.buffer.line(5_000_000),
            "line 5000000 xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
        );
        doc.set_caret(Pos::new(5_000_000, 2), false);
        doc.insert("MARK");
        assert!(doc.buffer.line(5_000_000).contains("liMARKne 5000000"));
        let out = std::env::temp_dir().join("waypad-big1g-out.txt");
        let t = std::time::Instant::now();
        doc.save_to(&out).unwrap();
        let save_dt = t.elapsed();
        let doc2 = Document::open_mapped("big2", &out).unwrap();
        assert_eq!(doc2.len_lines(), lines);
        assert!(doc2.buffer.line(5_000_000).contains("liMARKne 5000000"));
        assert_eq!(
            doc2.buffer.line(0),
            "line 0 xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"
        );
        eprintln!("open_mapped 1 GiB: open {open_dt:?}, stream-save {save_dt:?}, {lines} lines");
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn document_saves_utf16() {
        let dir = std::env::temp_dir().join(format!("waypad-enc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("u16.txt");
        let mut d = doc("abc");
        d.set_encoding(Encoding::Utf16Le);
        d.path = Some(path.clone());
        d.save().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);
        let d2 = Document::open("x", &path).unwrap();
        assert_eq!(d2.text(), "abc");
        assert_eq!(d2.encoding, Encoding::Utf16Le);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toggle_comment_op() {
        let mut d = doc("a\nb\nc");
        d.set_caret(Pos::new(1, 0), false);
        d.set_caret(Pos::new(2, 1), true);
        d.toggle_comment("// ");
        assert_eq!(d.text(), "a\n// b\n// c");
        assert_eq!(d.caret.line, 2);
        d.toggle_comment("// ");
        assert_eq!(d.text(), "a\nb\nc");
    }

    #[test]
    fn clipboard_text_falls_back_to_line() {
        let mut d = doc("one\ntwo\nthree");
        assert_eq!(d.text_for_clipboard(), "one\n");
        d.set_caret(Pos::new(1, 1), false);
        assert_eq!(d.text_for_clipboard(), "two\n");
        d.set_caret(Pos::new(2, 0), false);
        // Last line: no trailing newline.
        assert_eq!(d.text_for_clipboard(), "three");
        // A selection wins.
        d.anchor = Some(Pos::new(0, 1));
        d.caret = Pos::new(0, 3);
        assert_eq!(d.text_for_clipboard(), "ne");
    }

    #[test]
    fn join_lines_op() {
        let mut d = doc("a\nb\nc");
        d.set_caret(Pos::new(0, 1), false);
        d.join_lines();
        assert_eq!(d.text(), "a b\nc");
        assert_eq!(d.caret, Pos::new(0, 2));
        // Leading whitespace of the next line is dropped.
        d.join_lines();
        assert_eq!(d.text(), "a b c");
        // Joining an empty line removes it.
        let mut d = doc("x\n\ny");
        d.set_caret(Pos::new(0, 0), false);
        d.join_lines();
        assert_eq!(d.text(), "x\ny");
        // No-op on the last line.
        d.set_caret(Pos::new(1, 0), false);
        d.join_lines();
        assert_eq!(d.text(), "x\ny");
    }

    #[test]
    fn remove_lines_ops() {
        let mut d = doc("a\n\nb\n  \nc");
        d.remove_empty_lines();
        assert_eq!(d.text(), "a\nb\nc");
        let mut d = doc("a\nb\na\nc\nb");
        d.remove_duplicate_lines();
        assert_eq!(d.text(), "a\nb\nc");
        // Undo restores line by line.
        while d.can_undo() {
            d.undo();
        }
        assert_eq!(d.text(), "a\nb\na\nc\nb");
        // An active selection must not widen the per-line delete: only
        // the whitespace-only line goes away.
        let mut d = doc("a\n\nb\nc");
        d.set_caret(Pos::new(0, 0), false);
        d.set_caret(Pos::new(2, 0), true);
        d.remove_empty_lines();
        assert_eq!(d.text(), "a\nb\nc");
        let mut d = doc("a\nb\na\nc");
        d.set_caret(Pos::new(0, 0), false);
        d.set_caret(Pos::new(2, 0), true);
        d.remove_duplicate_lines();
        assert_eq!(d.text(), "a\nb\nc");
    }

    #[test]
    fn range_edits_never_merge_into_previous_typing_or_deleting() {
        let mut d = doc("a\n\n\n");
        d.set_caret(Pos::new(3, 0), false);
        d.backspace();
        assert_eq!(d.text(), "a\n\n");
        d.remove_empty_lines();
        assert_eq!(d.text(), "a");
        // Undo every step: the empty-line removals must not have been
        // folded into the backspace edit (whose caret snapshot was not
        // valid for the merged intermediate text), and every restored
        // caret must stay in range.
        let mut steps = 0;
        while d.undo() {
            steps += 1;
            assert!(d.caret <= d.buffer.doc_end(), "step {steps}: {:?}", d.caret);
            assert!(steps < 20);
        }
        assert_eq!(d.text(), "a\n\n\n");
    }

    #[test]
    fn undo_after_delete_range_and_word_delete_restores_everything() {
        // A range deletion followed by a contiguous backward word
        // delete used to merge into one malformed edit with an empty
        // placeholder, losing text on undo.
        let mut d = doc("\t(\t日本語\t");
        d.anchor = Some(Pos::new(0, 3));
        d.caret = Pos::new(0, 7);
        d.delete_to_line_end();
        assert_eq!(d.text(), "\t(\t");
        d.delete_word_back();
        assert_eq!(d.text(), "\t");
        assert!(d.undo());
        assert_eq!(d.text(), "\t(\t");
        assert!(d.undo());
        assert_eq!(d.text(), "\t(\t日本語\t");
    }

    #[test]
    fn redo_restores_case_transform_selection() {
        let mut d = doc("hello world");
        d.anchor = Some(Pos::new(0, 0));
        d.caret = Pos::new(0, 5);
        d.transform_case(CaseMode::Upper);
        assert_eq!(d.text(), "HELLO world");
        d.undo();
        assert_eq!(d.text(), "hello world");
        assert_eq!(d.selection_range(), Some((Pos::new(0, 0), Pos::new(0, 5))));
        d.redo();
        assert_eq!(d.text(), "HELLO world");
        assert_eq!(d.selection_range(), Some((Pos::new(0, 0), Pos::new(0, 5))));
    }

    #[test]
    fn indentation_conversion() {
        let mut d = doc("    a\n\tb\n  c\nd");
        d.convert_indentation(4, true);
        assert_eq!(d.text(), "\ta\n\tb\n  c\nd");
        d.convert_indentation(4, false);
        assert_eq!(d.text(), "    a\n    b\n  c\nd");
        // Selection-limited: only lines 1..2.
        let mut d = doc("  a\n  b\n  c");
        d.set_caret(Pos::new(1, 0), false);
        d.set_caret(Pos::new(2, 1), true);
        d.convert_indentation(4, true);
        // Line 1 converts to nothing (2 spaces stay), line 2 too: still spaces.
        assert_eq!(d.text(), "  a\n  b\n  c");
        let mut d = doc("    x\n    y");
        d.set_caret(Pos::new(1, 0), false);
        d.set_caret(Pos::new(1, 4), true);
        d.convert_indentation(4, true);
        assert_eq!(d.text(), "    x\n\ty");
    }

    #[test]
    fn sort_lines_op() {
        let mut d = doc("pear\napple\nfig");
        d.sort_lines(true);
        assert_eq!(d.text(), "apple\nfig\npear");
        assert_eq!(d.caret, Pos::new(0, 0));
        d.sort_lines(false);
        assert_eq!(d.text(), "pear\nfig\napple");
    }

    #[test]
    fn trim_whitespace_op() {
        let mut d = doc("a  \nb\t\nc ");
        d.set_caret(Pos::new(1, 1), false);
        d.trim_trailing_whitespace();
        assert_eq!(d.text(), "a\nb\nc");
        assert_eq!(d.caret.line, 1);
    }

    #[test]
    fn kill_line_ops() {
        let mut d = doc("hello world\nsecond");
        d.set_caret(Pos::new(0, 5), false);
        d.delete_to_line_end();
        assert_eq!(d.text(), "hello\nsecond");
        d.set_caret(Pos::new(1, 4), false);
        d.delete_to_line_start();
        assert_eq!(d.text(), "hello\nnd");
        // With a selection both just delete it.
        d.anchor = Some(Pos::new(0, 0));
        d.caret = Pos::new(0, 2);
        d.delete_to_line_end();
        assert_eq!(d.text(), "llo\nnd");
        d.undo();
        d.undo();
        assert_eq!(d.text(), "hello\nsecond");
    }

    #[test]
    fn indent_and_unindent_lines() {
        let mut d = doc("a\nb\nc");
        d.set_caret(Pos::new(0, 0), false);
        d.set_caret(Pos::new(1, 1), true);
        d.indent_lines(4);
        assert_eq!(d.text(), "    a\n    b\nc");
        assert_eq!(
            d.selection_range(),
            Some((Pos::new(0, 4), Pos::new(1, 5))),
            "indent keeps the selection over the indented lines"
        );
        d.set_caret(Pos::new(0, 0), false);
        d.set_caret(Pos::new(1, 1), true);
        d.unindent_lines(4);
        assert_eq!(d.text(), "a\nb\nc");
        assert_eq!(
            d.selection_range(),
            Some((Pos::new(0, 0), Pos::new(1, 0))),
            "unindent keeps the selection adjusted"
        );
        // A selection ending at column 0 does not include that line
        // (same rule as comment toggling).
        let mut d = doc("a\nb");
        d.set_caret(Pos::new(0, 0), false);
        d.set_caret(Pos::new(1, 0), true);
        d.indent_lines(2);
        assert_eq!(d.text(), "  a\nb");
        // A tab counts as one stop; the caret follows the removed prefix.
        let mut d = doc("\tabc");
        d.set_caret(Pos::new(0, 3), false);
        d.unindent_lines(4);
        assert_eq!(d.text(), "abc");
        assert_eq!(d.caret, Pos::new(0, 2));
        // Empty lines are left alone by indent.
        let mut d = doc("x\n\ny");
        d.set_caret(Pos::new(0, 0), false);
        d.set_caret(Pos::new(2, 1), true);
        d.indent_lines(2);
        assert_eq!(d.text(), "  x\n\n  y");
    }

    #[test]
    fn case_transforms() {
        let mut d = doc("Hello World");
        d.set_caret(Pos::new(0, 7), false);
        d.transform_case(CaseMode::Upper);
        assert_eq!(d.text(), "Hello WORLD");
        assert_eq!(d.selected_text().unwrap(), "WORLD");
        d.transform_case(CaseMode::Lower);
        assert_eq!(d.text(), "Hello world");
        d.transform_case(CaseMode::Swap);
        // Swapping the selected lowercase word yields all caps.
        assert_eq!(d.text(), "Hello WORLD");
    }
}
