//! Lightweight syntax highlighting: a line-oriented, stateful lexer
//! for the languages a plain-text editor commonly opens.
//!
//! The lexer is deliberately small (no parsing, no grammar): per line
//! it emits non-overlapping `(char_start, char_end, kind)` spans and
//! carries multi-line state (block comments, continued strings) to
//! the next line. Rendering caches one state per line in [`LexCache`]
//! so only lines up to the visible range are ever lexed.

use std::path::Path;

use crate::ui::Rgb;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    #[default]
    Plain,
    Rust,
    C,
    Cpp,
    Python,
    JavaScript,
    TypeScript,
    Json,
    Shell,
    Toml,
    Markdown,
    Html,
    Css,
    Sql,
    Yaml,
    Go,
    Java,
}

impl Lang {
    pub fn name(self) -> &'static str {
        match self {
            Lang::Plain => "Plain Text",
            Lang::Rust => "Rust",
            Lang::C => "C",
            Lang::Cpp => "C++",
            Lang::Python => "Python",
            Lang::JavaScript => "JavaScript",
            Lang::TypeScript => "TypeScript",
            Lang::Json => "JSON",
            Lang::Shell => "Shell",
            Lang::Toml => "TOML",
            Lang::Markdown => "Markdown",
            Lang::Html => "HTML/XML",
            Lang::Css => "CSS",
            Lang::Sql => "SQL",
            Lang::Yaml => "YAML",
            Lang::Go => "Go",
            Lang::Java => "Java",
        }
    }

    /// Stable key for the session file.
    pub fn key(self) -> &'static str {
        match self {
            Lang::Plain => "plain",
            Lang::Rust => "rust",
            Lang::C => "c",
            Lang::Cpp => "cpp",
            Lang::Python => "python",
            Lang::JavaScript => "javascript",
            Lang::TypeScript => "typescript",
            Lang::Json => "json",
            Lang::Shell => "shell",
            Lang::Toml => "toml",
            Lang::Markdown => "markdown",
            Lang::Html => "html",
            Lang::Css => "css",
            Lang::Sql => "sql",
            Lang::Yaml => "yaml",
            Lang::Go => "go",
            Lang::Java => "java",
        }
    }

    pub fn from_key(s: &str) -> Option<Lang> {
        ALL.iter().copied().find(|l| l.key() == s)
    }
}

pub const ALL: &[Lang] = &[
    Lang::Plain,
    Lang::Rust,
    Lang::C,
    Lang::Cpp,
    Lang::Python,
    Lang::JavaScript,
    Lang::TypeScript,
    Lang::Json,
    Lang::Shell,
    Lang::Toml,
    Lang::Markdown,
    Lang::Html,
    Lang::Css,
    Lang::Sql,
    Lang::Yaml,
    Lang::Go,
    Lang::Java,
];

/// Language from a file name/extension.
pub fn detect(path: Option<&Path>) -> Lang {
    let Some(path) = path else {
        return Lang::Plain;
    };
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "rs" => Lang::Rust,
        "c" | "h" => Lang::C,
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => Lang::Cpp,
        "py" | "pyw" => Lang::Python,
        "js" | "mjs" | "cjs" | "jsx" => Lang::JavaScript,
        "ts" | "tsx" | "mts" => Lang::TypeScript,
        "json" | "jsonc" => Lang::Json,
        "sh" | "bash" | "zsh" | "fish" => Lang::Shell,
        "toml" => Lang::Toml,
        "md" | "markdown" => Lang::Markdown,
        "html" | "htm" | "xml" | "svg" | "xhtml" => Lang::Html,
        "css" | "scss" | "less" => Lang::Css,
        "sql" => Lang::Sql,
        "yaml" | "yml" => Lang::Yaml,
        "go" => Lang::Go,
        "java" | "kt" | "kts" => Lang::Java,
        _ => Lang::Plain,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Comment,
    Str,
    Keyword,
    Number,
    Function,
    Preproc,
    Operator,
}

/// Token colours for the light/dark editor backgrounds (independent of
/// the widget palette: the editor surface is white or near-black).
pub fn color(kind: TokenKind, dark: bool) -> Rgb {
    let c = |r: f64, g: f64, b: f64| (r / 255.0, g / 255.0, b / 255.0);
    if dark {
        match kind {
            TokenKind::Plain => c(220.0, 220.0, 220.0),
            TokenKind::Comment => c(110.0, 140.0, 110.0),
            TokenKind::Str => c(206.0, 145.0, 120.0),
            TokenKind::Keyword => c(140.0, 175.0, 240.0),
            TokenKind::Number => c(220.0, 175.0, 110.0),
            TokenKind::Function => c(190.0, 170.0, 245.0),
            TokenKind::Preproc => c(220.0, 170.0, 130.0),
            TokenKind::Operator => c(180.0, 190.0, 200.0),
        }
    } else {
        match kind {
            TokenKind::Plain => c(35.0, 38.0, 41.0),
            TokenKind::Comment => c(100.0, 120.0, 100.0),
            TokenKind::Str => c(163.0, 21.0, 21.0),
            TokenKind::Keyword => c(0.0, 60.0, 160.0),
            TokenKind::Number => c(128.0, 64.0, 0.0),
            TokenKind::Function => c(90.0, 60.0, 150.0),
            TokenKind::Preproc => c(150.0, 90.0, 0.0),
            TokenKind::Operator => c(90.0, 95.0, 100.0),
        }
    }
}

/// Lexer state carried from the start of one line to the next.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LexState {
    /// Open multi-line construct: closing delimiter + span kind.
    block: Option<(&'static str, TokenKind)>,
    /// Unterminated single-line string continued on the next line.
    string: Option<char>,
}

/// Lexer states of one document, kept as sparse checkpoints plus a
/// sliding window: jumping deep into a file re-lexes at most
/// `CHECKPOINT_EVERY + WINDOW` lines instead of the whole prefix.
pub struct LexCache {
    revision: u64,
    lang: Lang,
    /// States at line starts every `CHECKPOINT_EVERY` lines, sorted.
    checkpoints: Vec<(usize, LexState)>,
    /// Contiguous states for `window_start..window_start + window.len()`.
    window_start: usize,
    window: Vec<LexState>,
}

const CHECKPOINT_EVERY: usize = 256;
const WINDOW: usize = 512;

impl LexCache {
    pub fn new() -> Self {
        Self {
            revision: u64::MAX,
            lang: Lang::Plain,
            checkpoints: vec![(0, LexState::default())],
            window_start: 0,
            window: Vec::new(),
        }
    }

    /// Drop cached states invalidated by a revision change. Text before
    /// the edited line is unchanged, so checkpoints before it stay
    /// valid; undo/redo (no span) keeps only the start.
    pub fn prepare(&mut self, lang: Lang, revision: u64, edit: Option<waypad_core::EditSpan>) {
        if self.lang != lang {
            self.lang = lang;
            self.revision = revision;
            self.checkpoints = vec![(0, LexState::default())];
            self.window_start = 0;
            self.window.clear();
            return;
        }
        if self.revision != revision {
            let keep = edit.map(|e| e.line).unwrap_or(0);
            self.checkpoints.retain(|(l, _)| *l <= keep);
            if self.checkpoints.is_empty() {
                self.checkpoints.push((0, LexState::default()));
            }
            self.window_start = 0;
            self.window.clear();
            self.revision = revision;
        }
    }

    /// Like [`LexCache::prepare`], but with the host document's edit
    /// spans: when several edits (or undo steps) happened since the
    /// last frame, checkpoints up to the earliest affected line are
    /// kept. `None` means the history cannot be trusted: re-lex from
    /// line 0.
    pub fn prepare_doc(&mut self, lang: Lang, doc: &waypad_core::Document) {
        if self.lang == lang && self.revision != doc.revision && self.revision != u64::MAX {
            match doc.spans_since(self.revision) {
                Some(spans) => {
                    let keep = spans.iter().map(|s| s.line).min().unwrap_or(0);
                    self.checkpoints.retain(|(l, _)| *l <= keep);
                    if self.checkpoints.is_empty() {
                        self.checkpoints.push((0, LexState::default()));
                    }
                    self.window_start = 0;
                    self.window.clear();
                }
                None => {
                    self.checkpoints = vec![(0, LexState::default())];
                    self.window_start = 0;
                    self.window.clear();
                }
            }
            self.revision = doc.revision;
            return;
        }
        self.prepare(lang, doc.revision, doc.last_edit);
    }

    fn checkpoint_before(&self, line: usize) -> (usize, LexState) {
        self.checkpoints
            .iter()
            .rev()
            .find(|(l, _)| *l <= line)
            .cloned()
            .unwrap_or((0, LexState::default()))
    }

    /// Make sure the state at the start of `line` is in the window.
    pub fn ensure_upto(&mut self, buffer: &waypad_core::TextBuffer, line: usize) {
        if line >= self.window_start && line < self.window_start + self.window.len() {
            return;
        }
        let line = line.min(buffer.line_count().saturating_sub(1));
        let (cp_line, mut st) = self.checkpoint_before(line);
        let last_cp = self.checkpoints.last().map(|(l, _)| *l).unwrap_or(0);
        let mut states = Vec::new();
        let mut cur = cp_line;
        let end = (line + WINDOW).min(buffer.line_count());
        while cur < end {
            states.push(st.clone());
            lex_line(self.lang, &buffer.line(cur), &mut st);
            cur += 1;
            // Record new checkpoints only beyond the furthest one.
            if cur % CHECKPOINT_EVERY == 0 && cur > last_cp {
                self.checkpoints.push((cur, st.clone()));
            }
        }
        self.window_start = cp_line;
        self.window = states;
    }

    /// State at the start of `line` (call `ensure_upto` first).
    pub fn start_state(&self, line: usize) -> LexState {
        if line >= self.window_start && line < self.window_start + self.window.len() {
            self.window[line - self.window_start].clone()
        } else {
            LexState::default()
        }
    }

    /// Lines held in the window (tests).
    pub fn lexed_lines(&self) -> usize {
        self.window.len()
    }

    /// Checkpoints recorded so far (tests).
    pub fn checkpoint_count(&self) -> usize {
        self.checkpoints.len()
    }
}

impl Default for LexCache {
    fn default() -> Self {
        Self::new()
    }
}

const C_KW: &[&str] = &[
    "auto", "break", "case", "char", "const", "continue", "default", "do", "double", "else",
    "enum", "extern", "float", "for", "goto", "if", "inline", "int", "long", "register", "return",
    "short", "signed", "sizeof", "static", "struct", "switch", "typedef", "union", "unsigned",
    "void", "volatile", "while", "NULL", "true", "false", "bool", "include", "define", "ifdef",
    "ifndef", "endif", "pragma",
];

const RUST_KW: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "union", "i8", "i16", "i32", "i64", "i128", "isize", "u8",
    "u16", "u32", "u64", "u128", "usize", "f32", "f64", "bool", "char", "str", "String", "Vec",
    "Option", "Result", "Some", "None", "Ok", "Err",
];

const PY_KW: &[&str] = &[
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif",
    "else", "except", "False", "finally", "for", "from", "global", "if", "import", "in", "is",
    "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return", "True", "try", "while",
    "with", "yield", "match", "case",
];

const JS_KW: &[&str] = &[
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "let",
    "new",
    "null",
    "of",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "undefined",
    "var",
    "void",
    "while",
    "with",
    "yield",
    "interface",
    "type",
    "enum",
    "implements",
    "private",
    "public",
    "protected",
    "readonly",
];

const SHELL_KW: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "in", "function", "return", "local", "export", "readonly", "shift", "source", "echo", "cd",
    "exit", "set", "unset", "trap", "wait", "exec",
];

const TOML_KW: &[&str] = &["true", "false", "inf", "nan"];

const GO_KW: &[&str] = &[
    "break",
    "case",
    "chan",
    "const",
    "continue",
    "default",
    "defer",
    "else",
    "fallthrough",
    "for",
    "func",
    "go",
    "goto",
    "if",
    "import",
    "interface",
    "map",
    "package",
    "range",
    "return",
    "select",
    "struct",
    "switch",
    "type",
    "var",
    "nil",
    "true",
    "false",
    "int",
    "int64",
    "uint",
    "string",
    "bool",
    "byte",
    "rune",
];

const JAVA_KW: &[&str] = &[
    "abstract",
    "assert",
    "boolean",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extends",
    "final",
    "finally",
    "float",
    "for",
    "if",
    "implements",
    "import",
    "instanceof",
    "int",
    "interface",
    "long",
    "new",
    "package",
    "private",
    "protected",
    "public",
    "return",
    "short",
    "static",
    "super",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "try",
    "void",
    "volatile",
    "while",
    "true",
    "false",
    "null",
    "var",
    "record",
    "fun",
    "val",
];

const SQL_KW: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "CREATE",
    "TABLE",
    "DROP",
    "ALTER",
    "ADD",
    "INDEX",
    "JOIN",
    "LEFT",
    "RIGHT",
    "INNER",
    "OUTER",
    "ON",
    "GROUP",
    "BY",
    "ORDER",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "AS",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "IN",
    "LIKE",
    "BETWEEN",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "PRIMARY",
    "KEY",
    "FOREIGN",
    "REFERENCES",
    "DISTINCT",
    "UNION",
    "ALL",
    "EXISTS",
    "select",
    "from",
    "where",
    "insert",
    "into",
    "values",
    "update",
    "set",
    "delete",
    "create",
    "table",
    "join",
    "on",
    "group",
    "by",
    "order",
    "limit",
    "as",
    "and",
    "or",
    "not",
    "null",
];

const CSS_KW: &[&str] = &[
    "important",
    "media",
    "import",
    "supports",
    "keyframes",
    "from",
    "to",
    "px",
    "em",
    "rem",
    "vh",
    "vw",
    "auto",
    "none",
    "block",
    "flex",
    "grid",
    "inline",
    "absolute",
    "relative",
    "fixed",
    "sticky",
    "inherit",
    "initial",
    "unset",
];

const YAML_KW: &[&str] = &["true", "false", "null", "yes", "no", "on", "off"];

struct Spec {
    line_comments: &'static [&'static str],
    block: Option<(&'static str, &'static str)>,
    quotes: &'static [char],
    keywords: &'static [&'static str],
    /// `#` at line start is a preprocessor directive (C family).
    preproc_hash: bool,
    /// Python-style triple-quoted strings.
    triple_quotes: bool,
}

/// Line-comment prefix used by toggle-comment, if the language has
/// one (block-only languages return None).
pub fn line_comment(lang: Lang) -> Option<&'static str> {
    match lang {
        Lang::Markdown | Lang::Html => None,
        _ => spec(lang).and_then(|s| s.line_comments.first().copied()),
    }
}

fn spec(lang: Lang) -> Option<&'static Spec> {
    macro_rules! spec {
        ($lc:expr, $blk:expr, $q:expr, $kw:expr, $pp:expr, $tq:expr) => {
            &Spec {
                line_comments: $lc,
                block: $blk,
                quotes: $q,
                keywords: $kw,
                preproc_hash: $pp,
                triple_quotes: $tq,
            }
        };
    }
    let s: &'static Spec = match lang {
        Lang::Rust => spec!(&["//"], Some(("/*", "*/")), &['"'], RUST_KW, false, false),
        Lang::C => spec!(&["//"], Some(("/*", "*/")), &['"'], C_KW, true, false),
        Lang::Cpp => spec!(&["//"], Some(("/*", "*/")), &['"'], C_KW, true, false),
        Lang::Python => spec!(&["#"], None, &['"', '\''], PY_KW, false, true),
        Lang::JavaScript => spec!(
            &["//"],
            Some(("/*", "*/")),
            &['"', '\'', '`'],
            JS_KW,
            false,
            false
        ),
        Lang::TypeScript => spec!(
            &["//"],
            Some(("/*", "*/")),
            &['"', '\'', '`'],
            JS_KW,
            false,
            false
        ),
        Lang::Json => spec!(&[], None, &['"'], &["true", "false", "null"], false, false),
        Lang::Shell => spec!(&["#"], None, &['"', '\''], SHELL_KW, false, false),
        Lang::Toml => spec!(&["#"], None, &['"', '\''], TOML_KW, false, false),
        Lang::Go => spec!(
            &["//"],
            Some(("/*", "*/")),
            &['"', '`'],
            GO_KW,
            false,
            false
        ),
        Lang::Java => spec!(&["//"], Some(("/*", "*/")), &['"'], JAVA_KW, false, false),
        Lang::Css => spec!(&[], Some(("/*", "*/")), &['"', '\''], CSS_KW, false, false),
        Lang::Sql => spec!(
            &["--"],
            Some(("/*", "*/")),
            &['\'', '"'],
            SQL_KW,
            false,
            false
        ),
        Lang::Yaml => spec!(&["#"], None, &['"', '\''], YAML_KW, false, false),
        _ => return None,
    };
    Some(s)
}

fn chars_of(s: &str) -> Vec<char> {
    s.chars().collect()
}

fn starts_with(chars: &[char], at: usize, pat: &str) -> bool {
    // Compare char by char: this runs per input char in the lexer, so
    // no per-call Vec of the pattern.
    let mut i = at;
    for pc in pat.chars() {
        if chars.get(i) != Some(&pc) {
            return false;
        }
        i += 1;
    }
    true
}

fn find_seq(chars: &[char], from: usize, pat: &str) -> Option<usize> {
    let plen = pat.chars().count();
    if plen == 0 {
        return Some(from);
    }
    if from + plen > chars.len() {
        return None;
    }
    let first = pat.chars().next()?;
    (from..=chars.len() - plen).find(|&i| chars[i] == first && starts_with(chars, i, pat))
}

fn string_end(chars: &[char], from: usize, quote: char) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars[i] == quote {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

/// Tokenise one line, updating the carried state.
pub fn lex_line(lang: Lang, line: &str, st: &mut LexState) -> Vec<(usize, usize, TokenKind)> {
    match lang {
        Lang::Markdown => return lex_markdown(line, st),
        Lang::Html => return lex_html(line, st),
        _ => {}
    }
    let len = line.chars().count();
    let Some(sp) = spec(lang) else {
        return vec![(0, len, TokenKind::Plain)];
    };
    let chars = chars_of(line);
    let mut out: Vec<(usize, usize, TokenKind)> = Vec::new();
    let mut i = 0usize;

    // Continue a multi-line construct from the previous line.
    if let Some((close, kind)) = st.block {
        match find_seq(&chars, 0, close) {
            Some(pos) => {
                let end = pos + close.chars().count();
                out.push((0, end, kind));
                st.block = None;
                i = end;
            }
            None => return vec![(0, len, kind)],
        }
    }
    if let Some(q) = st.string {
        match string_end(&chars, 0, q) {
            Some(end) => {
                out.push((0, end, TokenKind::Str));
                st.string = None;
                i = end;
            }
            None => return vec![(0, len, TokenKind::Str)],
        }
    }

    while i < chars.len() {
        // Line comment.
        if sp.line_comments.iter().any(|lc| starts_with(&chars, i, lc)) {
            out.push((i, len, TokenKind::Comment));
            break;
        }
        // Block comment.
        if let Some((open, close)) = sp.block {
            if starts_with(&chars, i, open) {
                let after_open = i + open.chars().count();
                if let Some(pos) = find_seq(&chars, after_open, close) {
                    let end = pos + close.chars().count();
                    out.push((i, end, TokenKind::Comment));
                    i = end;
                } else {
                    out.push((i, len, TokenKind::Comment));
                    st.block = Some((close, TokenKind::Comment));
                    i = len;
                }
                continue;
            }
        }
        let c = chars[i];
        // Char literal / lifetime: a single quote that is not a
        // configured string quote. `'a'`, `'\n'` and `'"'` are
        // literals (so the `"` inside must not open a string); a Rust
        // lifetime like `'a` is plain text.
        if c == '\'' && !sp.quotes.contains(&'\'') {
            let close = if chars.get(i + 1) == Some(&'\\') {
                i + 3
            } else {
                i + 2
            };
            if chars.get(close) == Some(&'\'') {
                out.push((i, close + 1, TokenKind::Str));
                i = close + 1;
            } else {
                i += 1;
            }
            continue;
        }
        // Strings (with Python triple-quote support).
        if sp.quotes.contains(&c) {
            if sp.triple_quotes && i + 2 < chars.len() && chars[i + 1] == c && chars[i + 2] == c {
                let close: &'static str = match c {
                    '"' => "\"\"\"",
                    _ => "'''",
                };
                if let Some(pos) = find_seq(&chars, i + 3, close) {
                    let end = pos + 3;
                    out.push((i, end, TokenKind::Str));
                    i = end;
                } else {
                    out.push((i, len, TokenKind::Str));
                    st.block = Some((close, TokenKind::Str));
                    i = len;
                }
                continue;
            }
            match string_end(&chars, i + 1, c) {
                Some(end) => {
                    out.push((i, end, TokenKind::Str));
                    i = end;
                }
                None => {
                    out.push((i, len, TokenKind::Str));
                    st.string = Some(c);
                    i = len;
                }
            }
            continue;
        }
        // Preprocessor directive.
        if sp.preproc_hash && c == '#' && chars[..i].iter().all(|ch| ch.is_whitespace()) {
            out.push((i, len, TokenKind::Preproc));
            break;
        }
        // Number.
        if c.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric()
                    || chars[i] == '.'
                    || chars[i] == '_'
                    || ((chars[i] == '+' || chars[i] == '-') && matches!(chars[i - 1], 'e' | 'E')))
            {
                i += 1;
            }
            out.push((start, i, TokenKind::Number));
            continue;
        }
        // Identifier / keyword / function call.
        if c.is_alphabetic() || c == '_' {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let kind = if sp.keywords.contains(&word.as_str()) {
                TokenKind::Keyword
            } else if chars.get(i) == Some(&'(') {
                TokenKind::Function
            } else {
                TokenKind::Plain
            };
            out.push((start, i, kind));
            continue;
        }
        // Operator / punctuation.
        if "!%&*+-/=<>?@^|~:;,.{}[]()".contains(c) {
            out.push((i, i + 1, TokenKind::Operator));
            i += 1;
            continue;
        }
        out.push((i, i + 1, TokenKind::Plain));
        i += 1;
    }
    merge(out)
}

fn merge(spans: Vec<(usize, usize, TokenKind)>) -> Vec<(usize, usize, TokenKind)> {
    let mut out: Vec<(usize, usize, TokenKind)> = Vec::with_capacity(spans.len());
    for (s, e, k) in spans {
        if s >= e {
            continue;
        }
        if let Some(last) = out.last_mut() {
            if last.1 == s && last.2 == k {
                last.1 = e;
                continue;
            }
        }
        out.push((s, e, k));
    }
    out
}

/// Markdown: fences, headings, quotes, list markers, inline code.
fn lex_markdown(line: &str, st: &mut LexState) -> Vec<(usize, usize, TokenKind)> {
    let len = line.chars().count();
    if st.block.is_some() {
        if line.trim_start().starts_with("```") {
            st.block = None;
            return vec![(0, len, TokenKind::Keyword)];
        }
        return vec![(0, len, TokenKind::Str)];
    }
    if line.trim_start().starts_with("```") {
        st.block = Some(("```", TokenKind::Str));
        return vec![(0, len, TokenKind::Keyword)];
    }
    let chars = chars_of(line);
    let first = chars.iter().position(|c| !c.is_whitespace()).unwrap_or(len);
    if chars[first..].starts_with(&['#']) {
        return vec![(0, len, TokenKind::Keyword)];
    }
    if chars[first..].starts_with(&['>']) {
        return vec![(0, len, TokenKind::Comment)];
    }
    if chars[first..].starts_with(&['-']) || chars[first..].starts_with(&['*']) {
        let mark = (first + 1).min(len);
        let mut out = vec![(0, mark, TokenKind::Operator)];
        if mark < len {
            out.push((mark, len, TokenKind::Plain));
        }
        return out;
    }
    // Inline `code` spans.
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            if let Some(close) = chars[i + 1..].iter().position(|c| *c == '`') {
                let end = i + 1 + close + 1;
                out.push((i, end, TokenKind::Str));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    // The renderer paints each span as-is, so the spans must cover
    // the whole line: fill the gaps between styled spans with plain.
    let mut filled = Vec::with_capacity(out.len() * 2 + 1);
    let mut pos = 0;
    for (s, e, kind) in out {
        if s > pos {
            filled.push((pos, s, TokenKind::Plain));
        }
        filled.push((s, e, kind));
        pos = e;
    }
    if pos < len || filled.is_empty() {
        filled.push((pos, len, TokenKind::Plain));
    }
    filled
}

/// HTML/XML: tags, attribute strings, comments.
fn lex_html(line: &str, st: &mut LexState) -> Vec<(usize, usize, TokenKind)> {
    let len = line.chars().count();
    let chars = chars_of(line);
    let mut out = Vec::new();
    let mut i = 0usize;
    if let Some((close, kind)) = st.block {
        match find_seq(&chars, 0, close) {
            Some(pos) => {
                let end = pos + close.chars().count();
                out.push((0, end, kind));
                st.block = None;
                i = end;
            }
            None => return vec![(0, len, kind)],
        }
    }
    if let Some(q) = st.string {
        // An attribute value left open on the previous line.
        match string_end(&chars, 0, q) {
            Some(end) => {
                out.push((0, end, TokenKind::Str));
                st.string = None;
                i = end;
            }
            None => return vec![(0, len, TokenKind::Str)],
        }
    }
    while i < chars.len() {
        if starts_with(&chars, i, "<!--") {
            if let Some(pos) = find_seq(&chars, i + 4, "-->") {
                let end = pos + 3;
                out.push((i, end, TokenKind::Comment));
                i = end;
            } else {
                out.push((i, len, TokenKind::Comment));
                st.block = Some(("-->", TokenKind::Comment));
                i = len;
            }
            continue;
        }
        if chars[i] == '<' {
            // Tag: colour the name as keyword, quoted attribute values as strings.
            let mut j = i + 1;
            if j < chars.len() && chars[j] == '/' {
                j += 1;
            }
            let name_start = j;
            while j < chars.len()
                && (chars[j].is_alphanumeric()
                    || chars[j] == '-'
                    || chars[j] == '_'
                    || chars[j] == ':'
                    || chars[j] == '!')
            {
                j += 1;
            }
            out.push((i, name_start, TokenKind::Plain));
            if name_start < j {
                out.push((name_start, j, TokenKind::Keyword));
            }
            // Attributes until '>'.
            while j < chars.len() && chars[j] != '>' {
                if chars[j] == '"' || chars[j] == '\'' {
                    let q = chars[j];
                    match string_end(&chars, j + 1, q) {
                        Some(end) => {
                            out.push((j, end, TokenKind::Str));
                            j = end;
                        }
                        None => {
                            out.push((j, len, TokenKind::Str));
                            st.string = Some(q);
                            j = len;
                        }
                    }
                } else {
                    let start = j;
                    j += 1;
                    while j < chars.len() && chars[j] != '>' && chars[j] != '"' && chars[j] != '\''
                    {
                        j += 1;
                    }
                    out.push((start, j, TokenKind::Plain));
                }
            }
            if j < chars.len() && chars[j] == '>' {
                out.push((j, j + 1, TokenKind::Plain));
                j += 1;
            }
            i = j;
            continue;
        }
        let start = i;
        i += 1;
        while i < chars.len() && chars[i] != '<' {
            i += 1;
        }
        out.push((start, i, TokenKind::Plain));
    }
    merge(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(lang: Lang, line: &str) -> Vec<(usize, usize, TokenKind)> {
        let mut st = LexState::default();
        lex_line(lang, line, &mut st)
    }

    #[test]
    fn lang_keys_roundtrip() {
        for l in ALL {
            assert_eq!(Lang::from_key(l.key()), Some(*l), "{l:?}");
        }
        assert_eq!(Lang::from_key("nope"), None);
    }

    #[test]
    fn line_comment_prefixes() {
        assert_eq!(line_comment(Lang::Rust), Some("//"));
        assert_eq!(line_comment(Lang::Python), Some("#"));
        assert_eq!(line_comment(Lang::Sql), Some("--"));
        assert_eq!(line_comment(Lang::Html), None);
        assert_eq!(line_comment(Lang::Json), None);
        assert_eq!(line_comment(Lang::Plain), None);
    }

    fn full_state(buf: &waypad_core::TextBuffer, line: usize) -> LexState {
        let mut st = LexState::default();
        for i in 0..line {
            lex_line(Lang::Rust, &buf.line(i), &mut st);
        }
        st
    }

    fn big_text() -> String {
        (0..3000)
            .map(|i| {
                if i % 7 == 0 {
                    format!("/* block {i}\n")
                } else {
                    format!("let x{i} = \"s\"; // c\n")
                }
            })
            .collect()
    }

    #[test]
    fn checkpointed_cache_matches_full_forward_lex() {
        let buf = waypad_core::TextBuffer::from_text(&big_text());
        let mut cache = LexCache::new();
        cache.prepare(Lang::Rust, 1, None);
        // Deep jumps are answered from checkpoints, not from line 0.
        for target in [2999usize, 5, 1500, 42, 2999, 700, 0, 1000, 257] {
            cache.ensure_upto(&buf, target);
            assert_eq!(
                cache.start_state(target),
                full_state(&buf, target),
                "line {target}"
            );
        }
        assert!(cache.checkpoint_count() > 5);
    }

    #[test]
    fn edit_invalidates_later_checkpoints() {
        let mut doc = waypad_core::Document::from_text("t", &big_text(), None);
        let mut cache = LexCache::new();
        cache.prepare(Lang::Rust, doc.revision, None);
        cache.ensure_upto(&doc.buffer, 2500);
        let before = cache.checkpoint_count();
        assert!(before > 5);
        // Edit at line 300: later checkpoints are dropped.
        doc.set_caret(waypad_core::Pos::new(300, 0), false);
        doc.insert("ABC\n");
        cache.prepare(Lang::Rust, doc.revision, doc.last_edit);
        assert!(cache.checkpoint_count() < before);
        cache.ensure_upto(&doc.buffer, 2500);
        assert_eq!(cache.start_state(2500), full_state(&doc.buffer, 2500));
    }

    #[test]
    fn detects_languages() {
        assert_eq!(detect(Some(Path::new("a.rs"))), Lang::Rust);
        assert_eq!(detect(Some(Path::new("a.PY"))), Lang::Python);
        assert_eq!(detect(Some(Path::new("x.json"))), Lang::Json);
        assert_eq!(detect(Some(Path::new("x.unknown"))), Lang::Plain);
        assert_eq!(detect(None), Lang::Plain);
    }

    #[test]
    fn rust_line_tokens() {
        let spans = kinds(Lang::Rust, "let x = 42; // answer");
        let word = |s: usize, e: usize| -> String {
            "let x = 42; // answer"
                .chars()
                .skip(s)
                .take(e - s)
                .collect()
        };
        assert!(spans
            .iter()
            .any(|(s, e, k)| *k == TokenKind::Keyword && word(*s, *e) == "let"));
        assert!(spans
            .iter()
            .any(|(s, e, k)| *k == TokenKind::Number && word(*s, *e) == "42"));
        assert!(spans
            .iter()
            .any(|(s, _, k)| *k == TokenKind::Comment && *s == 12));
    }

    #[test]
    fn rust_block_comment_spans_lines() {
        let mut st = LexState::default();
        let out = lex_line(Lang::Rust, "fn a() {} /* start", &mut st);
        assert_eq!(out.last().unwrap().2, TokenKind::Comment);
        assert!(st.block.is_some());
        let out = lex_line(Lang::Rust, "still comment", &mut st);
        assert_eq!(out, vec![(0, 13, TokenKind::Comment)]);
        let out = lex_line(Lang::Rust, "end */ let b = 1;", &mut st);
        assert_eq!(out[0].2, TokenKind::Comment);
        assert!(st.block.is_none());
        assert!(out.iter().any(|(_, _, k)| *k == TokenKind::Keyword));
    }

    #[test]
    fn unterminated_string_continues() {
        let mut st = LexState::default();
        let out = lex_line(Lang::Rust, "let s = \"abc", &mut st);
        assert_eq!(out.last().unwrap().2, TokenKind::Str);
        assert!(st.string.is_some());
        let out = lex_line(Lang::Rust, "def\";", &mut st);
        assert_eq!(out[0].2, TokenKind::Str);
        assert!(st.string.is_none());
    }

    #[test]
    fn html_multiline_attribute_string() {
        let mut st = LexState::default();
        let out = lex_line(Lang::Html, "<a href=\"one", &mut st);
        assert_eq!(out.last().unwrap().2, TokenKind::Str);
        assert!(st.string.is_some(), "attribute value stays open");
        let out = lex_line(Lang::Html, "two\">x</a>", &mut st);
        assert_eq!(out[0], (0, 4, TokenKind::Str));
        assert!(st.string.is_none());
    }

    #[test]
    fn char_literals_do_not_open_strings() {
        // The quote inside '"' is part of a char literal, not a string
        // start, and a lifetime is not a quote at all.
        let mut st = LexState::default();
        let spans = lex_line(Lang::Rust, "let q = '\"'; let s = \"x\";", &mut st);
        assert!(st.string.is_none(), "string state left open: {spans:?}");
        assert!(
            spans
                .iter()
                .any(|(s, e, k)| *k == TokenKind::Str && *s == 8 && *e == 11),
            "char literal span: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|(s, _, k)| *k == TokenKind::Str && *s == 21),
            "the real string still lexes: {spans:?}"
        );
        let spans = lex_line(Lang::Rust, "fn f<'a>(x: &'a str) {}", &mut st);
        assert!(st.string.is_none(), "lifetime opened a string: {spans:?}");
        // An escaped char literal.
        let spans = lex_line(Lang::Rust, "let n = '\\n';", &mut st);
        assert!(spans
            .iter()
            .any(|(_, _, k)| *k == TokenKind::Str));
    }

    #[test]
    fn python_triple_quote() {
        let mut st = LexState::default();
        let out = lex_line(Lang::Python, "x = \"\"\"doc", &mut st);
        assert_eq!(out.last().unwrap().2, TokenKind::Str);
        assert!(st.block.is_some());
        let out = lex_line(Lang::Python, "more doc", &mut st);
        assert_eq!(out, vec![(0, 8, TokenKind::Str)]);
        let out = lex_line(Lang::Python, "end\"\"\" + 1", &mut st);
        assert_eq!(out[0].2, TokenKind::Str);
        assert!(st.block.is_none());
    }

    #[test]
    fn json_strings_and_literals() {
        let spans = kinds(Lang::Json, "{\"key\": true, \"n\": 12}");
        assert!(spans.iter().any(|(_, _, k)| *k == TokenKind::Str));
        assert!(spans.iter().any(|(_, _, k)| *k == TokenKind::Keyword));
        assert!(spans.iter().any(|(_, _, k)| *k == TokenKind::Number));
    }

    #[test]
    fn markdown_fence_state() {
        let mut st = LexState::default();
        assert_eq!(
            lex_line(Lang::Markdown, "```rust", &mut st)[0].2,
            TokenKind::Keyword
        );
        assert_eq!(
            lex_line(Lang::Markdown, "let x = 1;", &mut st)[0].2,
            TokenKind::Str
        );
        assert_eq!(
            lex_line(Lang::Markdown, "```", &mut st)[0].2,
            TokenKind::Keyword
        );
        assert_eq!(
            lex_line(Lang::Markdown, "# Title", &mut st)[0].2,
            TokenKind::Keyword
        );
    }

    #[test]
    fn markdown_spans_cover_the_line() {
        // The renderer paints spans as-is: a gap means invisible text.
        for line in [
            "- First item with a description",
            "  * nested item",
            "text with `code` in the middle",
            "`only code`",
            "plain text",
        ] {
            let mut st = LexState::default();
            let spans = lex_line(Lang::Markdown, line, &mut st);
            let len = line.chars().count();
            assert_eq!(spans.first().unwrap().0, 0, "{line:?}");
            assert_eq!(spans.last().unwrap().1, len, "{line:?}");
            for pair in spans.windows(2) {
                assert_eq!(pair[0].1, pair[1].0, "gap in {line:?}: {spans:?}");
            }
        }
    }

    #[test]
    fn html_tag_and_comment() {
        let mut st = LexState::default();
        let spans = lex_line(Lang::Html, "<div class=\"x\">hi</div>", &mut st);
        assert!(spans.iter().any(|(_, _, k)| *k == TokenKind::Keyword));
        assert!(spans.iter().any(|(_, _, k)| *k == TokenKind::Str));
        let spans = lex_line(Lang::Html, "<!-- open", &mut st);
        assert_eq!(spans.last().unwrap().2, TokenKind::Comment);
        assert!(st.block.is_some());
    }

    #[test]
    fn spans_cover_without_overlap() {
        let mut st = LexState::default();
        for line in ["fn main() { let x: u32 = 1; }", "// done", "/* a", "b */"] {
            let spans = lex_line(Lang::Rust, line, &mut st);
            let mut at = 0;
            for (s, e, _) in spans {
                assert!(s >= at, "overlap at {s} < {at}");
                assert!(e > s);
                at = e;
            }
        }
    }

    #[test]
    fn fuzz_lexer_spans_stay_within_line_and_non_overlapping() {
        let langs = [
            Lang::Plain,
            Lang::Rust,
            Lang::C,
            Lang::Cpp,
            Lang::Python,
            Lang::JavaScript,
            Lang::TypeScript,
            Lang::Json,
            Lang::Shell,
            Lang::Toml,
            Lang::Markdown,
            Lang::Html,
            Lang::Css,
            Lang::Sql,
            Lang::Yaml,
            Lang::Go,
            Lang::Java,
        ];
        let pieces = [
            "fn", "let", "x", " ", "\t", "\"", "'", "`", "\\", "/", "*", "#", "<", ">",
            "<!--", "-->", "```", "\"\"\"", "0x1f", "42", "é", "日", "(", ")", "[", "]",
            "{", "}", ";", ",", ":", "=", "if", "return", "-", "_",
        ];
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            seed
        };
        for lang in langs {
            let mut st = LexState::default();
            for _ in 0..400 {
                let n = (next() >> 33) as usize % 24;
                let mut line = String::new();
                for _ in 0..n {
                    line.push_str(pieces[(next() >> 33) as usize % pieces.len()]);
                }
                let len = line.chars().count();
                let spans = lex_line(lang, &line, &mut st);
                let mut prev_end = 0usize;
                for (s, e, _) in spans {
                    assert!(s >= prev_end, "{lang:?} overlap {line:?}");
                    assert!(s <= e, "{lang:?} reversed span {line:?}");
                    assert!(e <= len, "{lang:?} span past line end {line:?}");
                    if len > 0 {
                        assert!(e > s, "{lang:?} empty span on non-empty line {line:?}");
                    }
                    prev_end = e;
                }
                // Every line kind may have gaps, but spans must be
                // valid char indices (the lexer counts chars).
                let _ = len;
            }
        }
    }

    #[test]
    fn cache_states_per_line() {
        let buf = waypad_core::TextBuffer::from_text("/* a\nb */\nlet x = 1;");
        let mut cache = LexCache::new();
        cache.prepare(Lang::Rust, 7, None);
        cache.ensure_upto(&buf, 2);
        // Line 1 starts inside a block comment; line 2 does not.
        let mut st = cache.start_state(1);
        assert_eq!(
            lex_line(Lang::Rust, "b */", &mut st)[0].2,
            TokenKind::Comment
        );
        // A revision change with an edit span keeps checkpoints before it.
        cache.prepare(
            Lang::Rust,
            8,
            Some(waypad_core::EditSpan {
                line: 2,
                old_lines: 1,
                new_lines: 1,
            }),
        );
        assert!(cache.checkpoint_count() >= 1);
    }
}
