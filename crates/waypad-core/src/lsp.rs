//! Language Server Protocol model: framing, positions, messages.
//!
//! Pure protocol code (no processes, no GUI) so it stays unit-testable
//! on any platform; spawning and the editor loop live in the frontend
//! (`crates/waypad/src/lsp_client.rs`). LSP positions are UTF-16 code
//! units per line, while waypad positions are char columns, so every
//! conversion goes through the helpers here.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::buffer::Pos;

// ---------------------------------------------------------------- framing

/// Encode one message body with its `Content-Length` header.
pub fn encode_frame(body: &str) -> Vec<u8> {
    format!("Content-Length: {}\r\n\r\n{}", body.len(), body).into_bytes()
}

/// Encode one JSON-RPC message.
pub fn encode_message(msg: &Value) -> Vec<u8> {
    encode_frame(&msg.to_string())
}

/// Upper bound on one LSP message body (256 MiB). A bogus or hostile
/// `Content-Length` must never make us allocate unbounded memory or
/// overflow `body_start + n`.
const MAX_FRAME_BODY: usize = 256 * 1024 * 1024;

/// Incremental `Content-Length` frame parser: feed arbitrary chunks
/// (a frame may split anywhere), get whole message bodies back.
#[derive(Default)]
pub struct FrameParser {
    buf: Vec<u8>,
}

impl FrameParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            // Headers end at CRLFCRLF (spec) or LFLF (some servers).
            let (head_end, body_start) = match find_subslice(&self.buf, b"\r\n\r\n") {
                Some(i) => (i, i + 4),
                None => match find_subslice(&self.buf, b"\n\n") {
                    Some(i) => (i, i + 2),
                    None => break,
                },
            };
            let header = String::from_utf8_lossy(&self.buf[..head_end]).into_owned();
            let len = parse_content_length(&header);
            match len {
                Some(n) if n <= MAX_FRAME_BODY => match body_start.checked_add(n) {
                    Some(end) if self.buf.len() >= end => {
                        let body = String::from_utf8_lossy(&self.buf[body_start..end]).into_owned();
                        self.buf.drain(..end);
                        out.push(body);
                    }
                    Some(_) => break, // body not complete yet
                    None => {
                        self.resync_header(body_start);
                    }
                },
                Some(_) | None => {
                    // Malformed or absurd header: drop it and resync on
                    // the next one instead of panicking or buffering forever.
                    self.resync_header(body_start);
                }
            }
        }
        out
    }

    /// Discard an unusable header so the next frame can be parsed.
    fn resync_header(&mut self, body_start: usize) {
        self.buf.drain(..body_start);
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_content_length(header: &str) -> Option<usize> {
    for line in header.lines() {
        let mut parts = line.splitn(2, ':');
        let name = parts.next().unwrap_or("").trim();
        if name.eq_ignore_ascii_case("content-length") {
            return parts.next()?.trim().parse().ok();
        }
    }
    None
}

// ---------------------------------------------------------------- positions

/// Char column -> LSP character (UTF-16 code units from the line start).
pub fn char_to_utf16(line: &str, char_col: usize) -> u32 {
    line.chars()
        .take(char_col)
        .map(|c| c.len_utf16() as u32)
        .sum()
}

/// LSP character (UTF-16 units) -> char column. A position landing
/// inside a surrogate pair clamps to that char's start.
pub fn utf16_to_char(line: &str, character: u32) -> usize {
    let mut units = 0u32;
    for (i, c) in line.chars().enumerate() {
        if units >= character {
            return i;
        }
        units += c.len_utf16() as u32;
        if units > character {
            return i;
        }
    }
    line.chars().count()
}

/// Waypad position -> LSP (line, character) for the given line text.
pub fn pos_to_lsp(line: &str, pos: Pos) -> (u32, u32) {
    (pos.line as u32, char_to_utf16(line, pos.col))
}

/// LSP (line, character) -> waypad position for the given line text.
pub fn lsp_to_pos(line_text: &str, line: u32, character: u32) -> Pos {
    Pos::new(line as usize, utf16_to_char(line_text, character))
}

// ---------------------------------------------------------------- URIs

fn uri_byte_ok(b: u8) -> bool {
    // Unreserved + path separators pass through; everything else is
    // percent-encoded (servers accept this, and it round-trips).
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/')
}

/// Absolute path -> `file://` URI.
pub fn path_to_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for &b in path.to_string_lossy().as_bytes() {
        if uri_byte_ok(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `file://` URI -> path (percent-decoded). Other schemes: None.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // file://host/path: only an empty/localhost host is a local file.
    let rest = if let Some(stripped) = rest.strip_prefix("localhost/") {
        let mut s = String::from("/");
        s.push_str(stripped);
        // Leak-free path: rebuild below from the owned string.
        return percent_decode(&s).map(PathBuf::from);
    } else if !rest.starts_with('/') {
        match rest.find('/') {
            Some(i) => &rest[i..],
            None => rest,
        }
    } else {
        rest
    };
    percent_decode(rest).map(PathBuf::from)
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let v = u8::from_str_radix(hex, 16).ok()?;
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

// ---------------------------------------------------------------- servers

/// One known external language server: which buffers it serves and
/// how to launch it (first binary found on PATH wins).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerSpec {
    pub language_id: &'static str,
    pub extensions: &'static [&'static str],
    /// (binary, default args) alternatives, in preference order.
    pub commands: &'static [(&'static str, &'static [&'static str])],
    /// Environment variable overriding the whole command line, e.g.
    /// `WAYPAD_LSP_RUST="rust-analyzer --offline"` (split on spaces).
    pub env_var: &'static str,
}

const RUST: ServerSpec = ServerSpec {
    language_id: "rust",
    extensions: &["rs"],
    commands: &[("rust-analyzer", &[])],
    env_var: "WAYPAD_LSP_RUST",
};
const C: ServerSpec = ServerSpec {
    language_id: "c",
    extensions: &["c", "h"],
    commands: &[("clangd", &[])],
    env_var: "WAYPAD_LSP_C",
};
const CPP: ServerSpec = ServerSpec {
    language_id: "cpp",
    extensions: &["cc", "cpp", "cxx", "hpp", "hh", "hxx"],
    commands: &[("clangd", &[])],
    env_var: "WAYPAD_LSP_CPP",
};
const PYTHON: ServerSpec = ServerSpec {
    language_id: "python",
    extensions: &["py", "pyw"],
    commands: &[("pyright-langserver", &["--stdio"]), ("pylsp", &[])],
    env_var: "WAYPAD_LSP_PYTHON",
};
const GO: ServerSpec = ServerSpec {
    language_id: "go",
    extensions: &["go"],
    commands: &[("gopls", &[])],
    env_var: "WAYPAD_LSP_GO",
};
const TYPESCRIPT: ServerSpec = ServerSpec {
    language_id: "typescript",
    extensions: &["ts", "mts", "cts"],
    commands: &[("typescript-language-server", &["--stdio"])],
    env_var: "WAYPAD_LSP_TYPESCRIPT",
};
const JAVASCRIPT: ServerSpec = ServerSpec {
    language_id: "javascript",
    extensions: &["js", "mjs", "cjs"],
    commands: &[("typescript-language-server", &["--stdio"])],
    env_var: "WAYPAD_LSP_JAVASCRIPT",
};
const JAVA: ServerSpec = ServerSpec {
    language_id: "java",
    extensions: &["java"],
    commands: &[("jdtls", &[])],
    env_var: "WAYPAD_LSP_JAVA",
};
const LUA: ServerSpec = ServerSpec {
    language_id: "lua",
    extensions: &["lua"],
    commands: &[("lua-language-server", &[])],
    env_var: "WAYPAD_LSP_LUA",
};

pub const SERVERS: &[ServerSpec] = &[RUST, C, CPP, PYTHON, GO, TYPESCRIPT, JAVASCRIPT, JAVA, LUA];

fn extension_of(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// The known server serving `path`, if any.
pub fn server_for_path(path: &Path) -> Option<&'static ServerSpec> {
    let ext = extension_of(path);
    SERVERS
        .iter()
        .find(|s| s.extensions.contains(&ext.as_str()))
}

/// LSP `languageId` for a path: from the server table where we have
/// one, else a small fixed map (tsx/jsx react flavours included).
pub fn language_id_for_path(path: &Path) -> Option<&'static str> {
    if let Some(spec) = server_for_path(path) {
        return Some(spec.language_id);
    }
    match extension_of(path).as_str() {
        "tsx" => Some("typescriptreact"),
        "jsx" => Some("javascriptreact"),
        "json" | "jsonc" => Some("json"),
        "md" | "markdown" => Some("markdown"),
        "toml" => Some("toml"),
        "sh" | "bash" | "zsh" => Some("shellscript"),
        "html" | "htm" => Some("html"),
        "css" => Some("css"),
        "yaml" | "yml" => Some("yaml"),
        "sql" => Some("sql"),
        _ => None,
    }
}

/// Find an executable in a PATH-style directory list.
pub fn find_on_path_in(name: &str, path_var: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if is_executable(&p) { Some(p) } else { None };
    }
    for dir in path_var.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = PathBuf::from(dir).join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        p.metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// The command line to spawn for `spec`: the `WAYPAD_LSP_*` override
/// when set, else the first known binary found on PATH (returned as
/// a full path so a missing binary never spawns a shell error page).
pub fn resolve_command(spec: &ServerSpec) -> Option<Vec<String>> {
    if let Ok(override_cmd) = std::env::var(spec.env_var) {
        let parts: Vec<String> = override_cmd
            .split_whitespace()
            .map(str::to_string)
            .collect();
        if !parts.is_empty() {
            return Some(parts);
        }
    }
    let path_var = std::env::var("PATH").unwrap_or_default();
    for &(bin, args) in spec.commands {
        if let Some(found) = find_on_path_in(bin, &path_var) {
            let mut cmd = vec![found.to_string_lossy().into_owned()];
            cmd.extend(args.iter().map(|s| s.to_string()));
            return Some(cmd);
        }
    }
    None
}

/// Short display name of a command line (the binary's file name).
pub fn command_name(cmdline: &[String]) -> String {
    cmdline
        .first()
        .map(|c| {
            Path::new(c)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| c.clone())
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------- diagnostics

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Information,
    Hint,
}

impl Severity {
    pub fn from_lsp(n: u64) -> Severity {
        match n {
            1 => Severity::Error,
            2 => Severity::Warning,
            3 => Severity::Information,
            _ => Severity::Hint,
        }
    }
}

/// A diagnostic as sent by the server: range in LSP units (line,
/// UTF-16 character). The frontend converts to char columns (it owns
/// the line texts) before display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspDiagnostic {
    pub start_line: u32,
    pub start_char: u32,
    pub end_line: u32,
    pub end_char: u32,
    pub severity: Severity,
    pub message: String,
    pub source: Option<String>,
}

/// A diagnostic ready to draw: range in waypad char positions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub start: Pos,
    pub end: Pos,
    pub severity: Severity,
    pub message: String,
    pub source: Option<String>,
}

/// Parse a `textDocument/publishDiagnostics` notification.
pub fn parse_diagnostics(params: &Value) -> Option<(String, Vec<LspDiagnostic>)> {
    let uri = params.get("uri")?.as_str()?.to_string();
    let mut out = Vec::new();
    if let Some(items) = params.get("diagnostics").and_then(Value::as_array) {
        for d in items {
            let Some(range) = d.get("range") else {
                continue;
            };
            let point = |p: &Value| {
                (
                    p.get("line").and_then(Value::as_u64).unwrap_or(0) as u32,
                    p.get("character").and_then(Value::as_u64).unwrap_or(0) as u32,
                )
            };
            let (sl, sc) = range.get("start").map(point).unwrap_or((0, 0));
            let (el, ec) = range.get("end").map(point).unwrap_or((sl, sc));
            out.push(LspDiagnostic {
                start_line: sl,
                start_char: sc,
                end_line: el,
                end_char: ec,
                severity: Severity::from_lsp(
                    d.get("severity").and_then(Value::as_u64).unwrap_or(1),
                ),
                message: d
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                source: d.get("source").and_then(Value::as_str).map(str::to_string),
            });
        }
    }
    Some((uri, out))
}

// ---------------------------------------------------------------- messages

pub fn request(id: i64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

pub fn response(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.clone(), "result": result })
}

/// `initialize` parameters: full document sync, hover and definition
/// (link support), diagnostics, UTF-16 positions (the default most
/// servers assume when `general.positionEncodings` is absent — we
/// still advertise it explicitly).
pub fn initialize_params(root_uri: &str, root_name: &str, pid: u32) -> Value {
    json!({
        "processId": pid,
        "rootUri": root_uri,
        "rootPath": uri_to_path(root_uri).map(|p| p.display().to_string()),
        "workspaceFolders": [{ "uri": root_uri, "name": root_name }],
        "clientInfo": { "name": "waypad", "version": env!("CARGO_PKG_VERSION") },
        "capabilities": {
            "general": { "positionEncodings": ["utf-16"] },
            "textDocument": {
                "synchronization": {
                    "dynamicRegistration": false,
                    "willSave": false,
                    "willSaveWaitUntil": false,
                    "didSave": true
                },
                "publishDiagnostics": {
                    "relatedInformation": false,
                    "versionSupport": false
                },
                "hover": { "dynamicRegistration": false, "contentFormat": ["markdown", "plaintext"] },
                "definition": { "dynamicRegistration": false, "linkSupport": true },
                "references": { "dynamicRegistration": false }
            },
            "workspace": { "configuration": false }
        }
    })
}

pub fn initialized_notification() -> Value {
    notification("initialized", json!({}))
}

pub fn did_open(uri: &str, language_id: &str, version: i32, text: &str) -> Value {
    notification(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": uri, "languageId": language_id,
                "version": version, "text": text
            }
        }),
    )
}

pub fn did_change(uri: &str, version: i32, text: &str) -> Value {
    notification(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri, "version": version },
            "contentChanges": [{ "text": text }]
        }),
    )
}

pub fn did_save(uri: &str) -> Value {
    notification(
        "textDocument/didSave",
        json!({ "textDocument": { "uri": uri } }),
    )
}

pub fn did_close(uri: &str) -> Value {
    notification(
        "textDocument/didClose",
        json!({ "textDocument": { "uri": uri } }),
    )
}

fn position_params(uri: &str, line: u32, character: u32) -> Value {
    json!({
        "textDocument": { "uri": uri },
        "position": { "line": line, "character": character }
    })
}

pub fn hover_request(id: i64, uri: &str, line: u32, character: u32) -> Value {
    request(
        id,
        "textDocument/hover",
        position_params(uri, line, character),
    )
}

pub fn definition_request(id: i64, uri: &str, line: u32, character: u32) -> Value {
    request(
        id,
        "textDocument/definition",
        position_params(uri, line, character),
    )
}

pub fn references_request(id: i64, uri: &str, line: u32, character: u32) -> Value {
    let mut params = position_params(uri, line, character);
    params["context"] = json!({ "includeDeclaration": true });
    request(id, "textDocument/references", params)
}

// ---------------------------------------------------------------- results

/// Extract plain-ish text from a hover result (`MarkupContent`,
/// a `MarkedString`, or an array of either). Fenced-code markers are
/// dropped: the popup draws plain text, not markdown.
pub fn parse_hover(result: &Value) -> Option<String> {
    fn one(v: &Value) -> Option<String> {
        if let Some(s) = v.as_str() {
            return Some(s.to_string());
        }
        // MarkupContent { kind, value } / MarkedString { value }
        v.get("value").and_then(Value::as_str).map(str::to_string)
    }
    let contents = result.get("contents")?;
    let text = match contents {
        Value::Array(items) => items
            .iter()
            .filter_map(one)
            .collect::<Vec<_>>()
            .join("\n\n"),
        other => one(other)?,
    };
    let cleaned: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim_start().starts_with("```"))
        .collect();
    let text = cleaned.join("\n").trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// One definition target: (uri, line, UTF-16 character).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspLocation {
    pub uri: String,
    pub line: u32,
    pub character: u32,
}

/// Parse a definition result: a single `Location`, an array of them,
/// or `LocationLink`s (target URI/selection range).
pub fn parse_locations(result: &Value) -> Vec<LspLocation> {
    fn one(v: &Value) -> Option<LspLocation> {
        let uri = v
            .get("uri")
            .or_else(|| v.get("targetUri"))
            .and_then(Value::as_str)?
            .to_string();
        let range = v.get("range").or_else(|| v.get("targetSelectionRange"))?;
        let start = range.get("start")?;
        Some(LspLocation {
            uri,
            line: start.get("line").and_then(Value::as_u64).unwrap_or(0) as u32,
            character: start.get("character").and_then(Value::as_u64).unwrap_or(0) as u32,
        })
    }
    match result {
        Value::Array(items) => items.iter().filter_map(one).collect(),
        Value::Null => Vec::new(),
        other => one(other).into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framing_roundtrip_and_chunk_splits() {
        let mut p = FrameParser::new();
        let a = encode_frame("{\"a\":1}");
        let b = encode_frame("{\"bb\":22}");
        let mut wire = a.clone();
        wire.extend_from_slice(&b);
        // Byte-by-byte: frames split anywhere must reassemble.
        let mut got = Vec::new();
        for chunk in wire.chunks(3) {
            got.extend(p.push(chunk));
        }
        assert_eq!(got, vec!["{\"a\":1}", "{\"bb\":22}"]);
        // Content-Type header is tolerated; malformed length resyncs.
        let mut p = FrameParser::new();
        let got = p.push(b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: 2\r\n\r\n{}");
        assert_eq!(got, vec!["{}"]);
        let got = p.push(b"Garbage: x\r\n\r\nContent-Length: 2\r\n\r\n[]");
        assert_eq!(got, vec!["[]"]);
    }

    #[test]
    fn utf16_conversion_handles_astral_chars() {
        // "a😀b": char cols 0,1,2,3; utf16 cols 0,1,3,4.
        let line = "a\u{1F600}b";
        assert_eq!(char_to_utf16(line, 0), 0);
        assert_eq!(char_to_utf16(line, 1), 1);
        assert_eq!(char_to_utf16(line, 2), 3);
        assert_eq!(char_to_utf16(line, 99), 4);
        assert_eq!(utf16_to_char(line, 0), 0);
        assert_eq!(utf16_to_char(line, 1), 1);
        assert_eq!(utf16_to_char(line, 3), 2);
        assert_eq!(utf16_to_char(line, 4), 3);
        // Inside the surrogate pair: clamps to the char start.
        assert_eq!(utf16_to_char(line, 2), 1);
        assert_eq!(utf16_to_char(line, 99), 3);
        assert_eq!(pos_to_lsp(line, Pos::new(2, 2)), (2, 3));
        assert_eq!(lsp_to_pos(line, 2, 3), Pos::new(2, 2));
    }

    #[test]
    fn uri_roundtrip_percent_encodes() {
        let p = PathBuf::from("/tmp/my proj/a#b.rs");
        let uri = path_to_uri(&p);
        assert_eq!(uri, "file:///tmp/my%20proj/a%23b.rs");
        assert_eq!(uri_to_path(&uri), Some(p));
        assert_eq!(uri_to_path("untitled:1"), None);
        assert_eq!(
            uri_to_path("file://localhost/tmp/x.rs"),
            Some(PathBuf::from("/tmp/x.rs"))
        );
    }

    #[test]
    fn server_table_and_path_lookup() {
        assert_eq!(
            server_for_path(Path::new("a.rs")).unwrap().language_id,
            "rust"
        );
        assert_eq!(
            server_for_path(Path::new("a.hpp")).unwrap().language_id,
            "cpp"
        );
        assert_eq!(server_for_path(Path::new("a.txt")), None);
        assert_eq!(
            language_id_for_path(Path::new("a.tsx")),
            Some("typescriptreact")
        );
        assert_eq!(language_id_for_path(Path::new("a.md")), Some("markdown"));
        // PATH lookup against a temp dir with one executable file.
        let dir = std::env::temp_dir().join(format!("waypad-lsp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("fake-server");
        std::fs::write(&fake, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_var = dir.to_string_lossy().into_owned();
        assert_eq!(
            find_on_path_in("fake-server", &path_var),
            Some(fake.clone())
        );
        assert_eq!(find_on_path_in("nope-server", &path_var), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_diagnostics_hover_and_locations() {
        let (uri, diags) = parse_diagnostics(&json!({
            "uri": "file:///tmp/a.rs",
            "diagnostics": [
                { "range": { "start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5} },
                  "severity": 1, "message": "bad thing", "source": "rustc" },
                { "range": { "start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1} },
                  "message": "mystery" }
            ]
        }))
        .unwrap();
        assert_eq!(uri, "file:///tmp/a.rs");
        assert_eq!(diags.len(), 2);
        assert_eq!(diags[0].severity, Severity::Error);
        assert_eq!(diags[0].source.as_deref(), Some("rustc"));
        assert_eq!(diags[1].severity, Severity::Error); // default 1

        let hover = parse_hover(&json!({
            "contents": { "kind": "markdown", "value": "```rust\nfn f()\n```\ndoes f" }
        }))
        .unwrap();
        assert_eq!(hover, "fn f()\ndoes f");
        let hover = parse_hover(&json!({
            "contents": [{ "language": "rust", "value": "one" }, { "value": "two" }]
        }))
        .unwrap();
        assert_eq!(hover, "one\n\ntwo");
        assert_eq!(parse_hover(&json!({ "contents": { "value": "  " } })), None);

        let locs = parse_locations(&json!({
            "uri": "file:///tmp/b.rs",
            "range": { "start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 9} }
        }));
        assert_eq!(locs.len(), 1);
        assert_eq!((locs[0].line, locs[0].character), (3, 4));
        let locs = parse_locations(&json!([
            { "targetUri": "file:///tmp/c.rs",
              "targetSelectionRange": { "start": {"line": 7, "character": 1}, "end": {"line": 7, "character": 2} } }
        ]));
        assert_eq!(locs[0].uri, "file:///tmp/c.rs");
        assert!(parse_locations(&Value::Null).is_empty());
    }

    #[test]
    fn frame_parser_rejects_absurd_content_length() {
        let mut p = FrameParser::new();
        // usize::MAX would overflow body_start + n (or OOM).
        assert!(p
            .push(b"Content-Length: 18446744073709551615\r\n\r\n")
            .is_empty());
        // After discarding the malformed header, a valid frame parses.
        assert_eq!(p.push(b"Content-Length: 2\r\n\r\n{}"), vec!["{}"]);
    }

    #[test]
    fn frame_parser_fuzz_arbitrary_chunks_and_headers() {
        let mut state: u64 = 0x5eed_1234_5678_9abc;
        let mut rnd = |n: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 33) as usize) % n.max(1)
        };
        let mut parser = FrameParser::new();
        let mut collected = String::new();
        for _ in 0..4000 {
            let chunk_len = 1 + rnd(32);
            let mut chunk = Vec::with_capacity(chunk_len);
            for _ in 0..chunk_len {
                let b = match rnd(12) {
                    0 => b'\r',
                    1 => b'\n',
                    2 => b':',
                    3 => b' ',
                    4..=6 => b'0' + (rnd(10) as u8),
                    _ => b'a' + (rnd(26) as u8),
                };
                chunk.push(b);
            }
            for body in parser.push(&chunk) {
                // Every returned body was explicitly framed by a
                // parseable, bounded Content-Length header.
                assert!(body.len() <= MAX_FRAME_BODY);
                collected.push_str(&body);
            }
        }
        let _ = collected;
        // A clean stream still parses from a fresh parser.
        let mut clean = FrameParser::new();
        assert_eq!(clean.push(b"Content-Length: 3\r\n\r\n hi"), vec![" hi"]);
    }

    #[test]
    fn message_builders_shape() {
        let init = initialize_params("file:///tmp/p", "p", 42);
        assert_eq!(init["rootUri"], "file:///tmp/p");
        assert_eq!(
            init["capabilities"]["textDocument"]["synchronization"]["didSave"],
            true
        );
        let open = did_open("file:///tmp/a.rs", "rust", 1, "fn f(){}");
        assert_eq!(open["method"], "textDocument/didOpen");
        assert_eq!(open["params"]["textDocument"]["languageId"], "rust");
        assert!(open.get("id").is_none());
        let hov = hover_request(9, "file:///tmp/a.rs", 1, 2);
        assert_eq!(hov["id"], 9);
        assert_eq!(
            hov["params"]["position"],
            json!({ "line": 1, "character": 2 })
        );
        let refs = references_request(10, "file:///tmp/a.rs", 3, 4);
        assert_eq!(refs["method"], "textDocument/references");
        assert_eq!(
            refs["params"]["context"],
            json!({ "includeDeclaration": true })
        );
        assert_eq!(
            refs["params"]["position"],
            json!({ "line": 3, "character": 4 })
        );
    }
}
