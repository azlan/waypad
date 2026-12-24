//! waypad-core: the platform-agnostic editor backend.
//!
//! - [`buffer`]: line-based text buffer with char-accurate positions
//! - [`document`]: buffer + caret/selection + undo/redo + file I/O
//! - [`session`]: serializable state of the whole editor session
//! - [`persist`]: session and buffer-backup storage on disk
//! - [`search`]: document-wide (multi-line) find and match collection
//! - [`multicursor`]: Sublime-style multiple carets and selections
//! - [`filepicker`]: file-browser model behind the in-app open/save dialog

pub mod buffer;
pub mod docstore;
pub mod document;
pub mod filepicker;
pub mod findfiles;
pub mod largefile;
pub mod lsp;
pub mod multicursor;
pub mod persist;
pub mod piece_table;
pub mod probe;
pub mod quickopen;
pub mod search;
pub mod session;

pub use buffer::{Pos, TextBuffer};
pub use docstore::{DocId, DocumentStore};
pub use document::{
    text_stats, CaseMode, Document, EditSpan, Encoding, LineEnding, LineEndingInfo, Movement,
    TextStats,
};
pub use findfiles::{find_in_files, Hit, SearchOptions};
pub use largefile::{LargeFile, LineIndex, LineView, MappedFile, TranscodeKind, TranscodedSource};
pub use lsp::{Diagnostic, LspDiagnostic, Severity};
pub use multicursor::Cursor;
pub use persist::{Paths, Store};
pub use piece_table::{ByteSource, PieceLines, PieceTable};
pub use probe::{probe_file, FileProbe};
pub use quickopen::{collect_files, filter_indices, QuickFile};
pub use session::{
    EditorSettings, LayoutNode, PaneSession, Session, SidebarState, SplitDir, TabSession,
    WindowState,
};
