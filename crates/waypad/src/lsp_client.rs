//! LSP client: spawns external language servers (rust-analyzer,
//! clangd, gopls, ...) and proxies the editor's buffers to them.
//!
//! One child process per (command line, workspace root), each with a
//! reader thread forwarding framed messages over a channel. The
//! reader thread also answers server->client requests with null
//! results (progress, configuration) so servers never stall waiting
//! on us, and pokes a wake pipe so the Wayland loop's `poll` returns
//! as soon as a message lands (no periodic polling while idle).
//! Documents sync in full (`didOpen`/`didChange`/`didClose`), with
//! changes debounced in the hub; the hub is driven from `App::tick`.
//! All protocol shaping lives in `waypad_core::lsp`.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use waypad_core::lsp;

/// Quiet period before an edited buffer is re-synced to its server.
const SYNC_DEBOUNCE: Duration = Duration::from_millis(300);

/// Work for the app layer produced by polling the hub.
#[derive(Debug)]
pub enum LspEffect {
    /// Raw (UTF-16) diagnostics; the app converts them to char
    /// columns with the document's own line texts, then stores them
    /// back via [`LspHub::set_diagnostics`].
    Diagnostics {
        uri: String,
        diagnostics: Vec<lsp::LspDiagnostic>,
    },
    Hover {
        anchor: (f64, f64),
        text: String,
    },
    Definition(lsp::LspLocation),
    References(Vec<lsp::LspLocation>),
    /// One-line note for the status bar.
    Status(String),
}

/// One open buffer as the app wants it synced this round. `text` is
/// only materialized by the caller when the hub revision differs.
pub struct SyncDoc {
    pub uri: String,
    pub language_id: String,
    pub root_uri: String,
    pub root_name: String,
    pub command: Vec<String>,
    pub server_name: String,
    pub revision: u64,
    pub text: String,
}

type ClientKey = (String, String); // (command line, root uri)

fn key_of(doc: &SyncDoc) -> ClientKey {
    (doc.command.join(" "), doc.root_uri.clone())
}

// ---------------------------------------------------------------- client

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ClientState {
    Initializing,
    Ready,
    Dead,
}

#[derive(Clone, Copy)]
enum PendingKind {
    Hover { anchor: (f64, f64) },
    Definition,
    References,
}

#[derive(Debug)]
enum ClientEvent {
    Ready,
    Diagnostics {
        uri: String,
        diagnostics: Vec<lsp::LspDiagnostic>,
    },
    Hover {
        anchor: (f64, f64),
        text: Option<String>,
    },
    Definition(Option<lsp::LspLocation>),
    References(Vec<lsp::LspLocation>),
    ShowMessage(String),
    Dead,
}

enum Wire {
    Msg(Value),
    Eof,
}

struct SentDoc {
    version: i32,
    revision: u64,
}

pub struct LspClient {
    name: String,
    stdin: Arc<Mutex<ChildStdin>>,
    child: Option<Child>,
    rx: mpsc::Receiver<Wire>,
    state: ClientState,
    next_id: i64,
    init_id: i64,
    pending: HashMap<i64, PendingKind>,
    open_docs: HashMap<String, SentDoc>,
}

fn write_frame(stdin: &Arc<Mutex<ChildStdin>>, msg: &Value) -> std::io::Result<()> {
    let mut w = stdin.lock().unwrap();
    w.write_all(&lsp::encode_message(msg))?;
    w.flush()
}

/// Reader-thread auto-reply for a server->client request: null, except
/// `workspace/configuration` which gets one null per requested item.
fn auto_reply(msg: &Value) -> Value {
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let result = if msg.get("method").and_then(Value::as_str) == Some("workspace/configuration") {
        let n = msg
            .get("params")
            .and_then(|p| p.get("items"))
            .and_then(Value::as_array)
            .map(|a| a.len())
            .unwrap_or(1);
        json!(vec![Value::Null; n])
    } else {
        Value::Null
    };
    lsp::response(&id, result)
}

impl LspClient {
    fn spawn(
        name: String,
        cmdline: &[String],
        root_uri: &str,
        root_name: &str,
        wake_w: Option<OwnedFd>,
    ) -> std::io::Result<LspClient> {
        let mut cmd = Command::new(&cmdline[0]);
        cmd.args(&cmdline[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        // Server chatter goes to our stderr only on request: a GUI
        // launched from a terminal would otherwise drown in logs.
        if std::env::var_os("WAYPAD_LSP_DEBUG").is_some() {
            cmd.stderr(Stdio::inherit());
        } else {
            cmd.stderr(Stdio::null());
        }
        let mut child = cmd.spawn()?;
        let stdin = Arc::new(Mutex::new(child.stdin.take().expect("piped stdin")));
        let mut stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = mpsc::channel::<Wire>();
        let thread_stdin = Arc::clone(&stdin);
        std::thread::spawn(move || {
            let mut parser = lsp::FrameParser::new();
            let mut buf = [0u8; 8192];
            let wake = || {
                if let Some(fd) = wake_w.as_ref() {
                    // Best effort: a full pipe just drains slower.
                    let mut f = std::mem::ManuallyDrop::new(unsafe {
                        std::fs::File::from_raw_fd(fd.as_raw_fd())
                    });
                    let _ = f.write_all(&[1u8]);
                }
            };
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        let _ = tx.send(Wire::Eof);
                        wake();
                        break;
                    }
                    Ok(n) => {
                        for body in parser.push(&buf[..n]) {
                            let Ok(msg) = serde_json::from_str::<Value>(&body) else {
                                continue;
                            };
                            let is_request = msg.get("id").is_some() && msg.get("method").is_some();
                            if is_request {
                                // Answer here: the writer lock is the
                                // only shared state, no main-thread hop.
                                let _ = write_frame(&thread_stdin, &auto_reply(&msg));
                                continue;
                            }
                            if tx.send(Wire::Msg(msg)).is_err() {
                                return;
                            }
                            wake();
                        }
                    }
                }
            }
        });
        let mut client = LspClient {
            name,
            stdin,
            child: Some(child),
            rx,
            state: ClientState::Initializing,
            next_id: 10,
            init_id: 1,
            pending: HashMap::new(),
            open_docs: HashMap::new(),
        };
        let init = lsp::request(
            client.init_id,
            "initialize",
            lsp::initialize_params(root_uri, root_name, std::process::id()),
        );
        if write_frame(&client.stdin, &init).is_err() {
            client.state = ClientState::Dead;
        }
        Ok(client)
    }

    fn is_ready(&self) -> bool {
        self.state == ClientState::Ready
    }

    fn send(&mut self, msg: &Value) -> bool {
        if self.state == ClientState::Dead {
            return false;
        }
        write_frame(&self.stdin, msg).is_ok()
    }

    fn alloc_id(&mut self) -> i64 {
        self.next_id += 1;
        self.next_id
    }

    fn open_doc(&mut self, uri: &str, language_id: &str, revision: u64, text: &str) {
        if self.send(&lsp::did_open(uri, language_id, 1, text)) {
            self.open_docs.insert(
                uri.to_string(),
                SentDoc {
                    version: 1,
                    revision,
                },
            );
        }
    }

    fn change_doc(&mut self, uri: &str, revision: u64, text: &str) {
        let Some(version) = self.open_docs.get(uri).map(|s| s.version + 1) else {
            return;
        };
        if self.send(&lsp::did_change(uri, version, text)) {
            if let Some(sent) = self.open_docs.get_mut(uri) {
                sent.version = version;
                sent.revision = revision;
            }
        }
    }

    fn close_doc(&mut self, uri: &str) {
        self.send(&lsp::did_close(uri));
        self.open_docs.remove(uri);
    }

    fn save_doc(&mut self, uri: &str) {
        if self.open_docs.contains_key(uri) {
            self.send(&lsp::did_save(uri));
        }
    }

    fn request_hover(&mut self, uri: &str, line: u32, character: u32, anchor: (f64, f64)) -> bool {
        if !self.is_ready() || !self.open_docs.contains_key(uri) {
            return false;
        }
        let id = self.alloc_id();
        self.pending.insert(id, PendingKind::Hover { anchor });
        self.send(&lsp::hover_request(id, uri, line, character))
    }

    fn request_definition(&mut self, uri: &str, line: u32, character: u32) -> bool {
        if !self.is_ready() || !self.open_docs.contains_key(uri) {
            return false;
        }
        let id = self.alloc_id();
        self.pending.insert(id, PendingKind::Definition);
        self.send(&lsp::definition_request(id, uri, line, character))
    }

    fn request_references(&mut self, uri: &str, line: u32, character: u32) -> bool {
        if !self.is_ready() || !self.open_docs.contains_key(uri) {
            return false;
        }
        let id = self.alloc_id();
        self.pending.insert(id, PendingKind::References);
        self.send(&lsp::references_request(id, uri, line, character))
    }

    fn poll_events(&mut self) -> Vec<ClientEvent> {
        let mut out = Vec::new();
        while let Ok(wire) = self.rx.try_recv() {
            match wire {
                Wire::Eof => {
                    if self.state != ClientState::Dead {
                        self.state = ClientState::Dead;
                        out.push(ClientEvent::Dead);
                    }
                }
                Wire::Msg(msg) => {
                    if let Some(method) = msg.get("method").and_then(Value::as_str) {
                        match method {
                            "textDocument/publishDiagnostics" => {
                                if let Some(params) = msg.get("params") {
                                    if let Some((uri, diagnostics)) = lsp::parse_diagnostics(params)
                                    {
                                        out.push(ClientEvent::Diagnostics { uri, diagnostics });
                                    }
                                }
                            }
                            "window/showMessage" => {
                                if let Some(text) = msg
                                    .get("params")
                                    .and_then(|p| p.get("message"))
                                    .and_then(Value::as_str)
                                {
                                    out.push(ClientEvent::ShowMessage(text.to_string()));
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }
                    // Response (id, no method).
                    let Some(id) = msg.get("id").and_then(Value::as_i64) else {
                        continue;
                    };
                    if self.state == ClientState::Initializing && id == self.init_id {
                        self.state = ClientState::Ready;
                        self.send(&lsp::initialized_notification());
                        out.push(ClientEvent::Ready);
                        continue;
                    }
                    let Some(kind) = self.pending.remove(&id) else {
                        continue;
                    };
                    let result = msg.get("result").cloned().unwrap_or(Value::Null);
                    match kind {
                        PendingKind::Hover { anchor } => {
                            out.push(ClientEvent::Hover {
                                anchor,
                                text: lsp::parse_hover(&result),
                            });
                        }
                        PendingKind::Definition => {
                            out.push(ClientEvent::Definition(
                                lsp::parse_locations(&result).into_iter().next(),
                            ));
                        }
                        PendingKind::References => {
                            out.push(ClientEvent::References(lsp::parse_locations(&result)));
                        }
                    }
                }
            }
        }
        out
    }

    /// Polite shutdown, then a kill if the server dawdles: the editor
    /// is exiting, so a bounded wait is all this may spend.
    fn shutdown(&mut self) {
        if self.state != ClientState::Dead {
            let id = self.alloc_id();
            let _ = self.send(&lsp::request(id, "shutdown", Value::Null));
            let _ = self.send(&lsp::notification("exit", Value::Null));
        }
        self.state = ClientState::Dead;
        if let Some(mut child) = self.child.take() {
            for _ in 0..30 {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        // A leaked language server would outlive the editor (tests
        // drop clients without a polite shutdown).
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// ---------------------------------------------------------------- hub

pub struct LspHub {
    clients: HashMap<ClientKey, LspClient>,
    diagnostics: HashMap<String, Vec<lsp::Diagnostic>>,
    wake_r: Option<OwnedFd>,
    wake_w: Option<OwnedFd>,
    /// Keys whose spawn/startup failed: never retry this session
    /// (a missing rust-analyzer must not be re-exec'd per keystroke).
    failed: HashSet<ClientKey>,
    /// Uri -> when its changed revision was first seen (debounce).
    pending_change: HashMap<String, Instant>,
    /// Whether `sync` may spawn servers. Off in unit tests (they
    /// must never talk to the user's toolchain); the hub test flips
    /// it on to drive a fake server. The app only calls `sync` from
    /// its event-loop tick, which tests do not run.
    allow_spawn: bool,
}

impl Default for LspHub {
    fn default() -> Self {
        Self::new()
    }
}

impl LspHub {
    pub fn new() -> Self {
        // Nonblocking pipe: reader threads poke it, the Wayland loop
        // polls its read end and drains it in `drain_wake`.
        let mut fds = [0i32; 2];
        let (r, w) = unsafe {
            if libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) == 0 {
                (
                    Some(OwnedFd::from_raw_fd(fds[0])),
                    Some(OwnedFd::from_raw_fd(fds[1])),
                )
            } else {
                (None, None)
            }
        };
        Self {
            clients: HashMap::new(),
            diagnostics: HashMap::new(),
            wake_r: r,
            wake_w: w,
            failed: HashSet::new(),
            pending_change: HashMap::new(),
            allow_spawn: !cfg!(test),
        }
    }

    /// Read end of the wake pipe (for the event loop's poll).
    pub fn wake_fd(&self) -> Option<i32> {
        self.wake_r.as_ref().map(|f| f.as_raw_fd())
    }

    pub fn drain_wake(&self) {
        let Some(fd) = self.wake_r.as_ref() else {
            return;
        };
        let mut f =
            std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd.as_raw_fd()) });
        let mut buf = [0u8; 256];
        // O_NONBLOCK: Err(WouldBlock)/Ok(0) both mean drained.
        while matches!(f.read(&mut buf), Ok(n) if n > 0) {}
    }

    pub fn has_clients(&self) -> bool {
        self.clients.values().any(|c| c.state != ClientState::Dead)
    }

    /// Milliseconds until the sync state next needs a tick (a
    /// debounced change coming due, or a server still initializing),
    /// for the event loop's timeout.
    pub fn next_due(&self) -> Option<Duration> {
        let mut due: Option<Duration> = None;
        for first_seen in self.pending_change.values() {
            let left = SYNC_DEBOUNCE.saturating_sub(first_seen.elapsed());
            due = Some(due.map_or(left, |d: Duration| d.min(left)));
        }
        if self
            .clients
            .values()
            .any(|c| c.state == ClientState::Initializing)
        {
            due = Some(due.map_or(Duration::from_millis(250), |d: Duration| {
                d.min(Duration::from_millis(250))
            }));
        }
        due
    }

    /// Revision last sent for `uri`, so the caller can skip copying
    /// the buffer text when nothing changed.
    pub fn doc_sent_revision(&self, uri: &str) -> Option<u64> {
        self.clients
            .values()
            .filter_map(|c| c.open_docs.get(uri))
            .map(|s| s.revision)
            .next()
    }

    pub fn has_server_for(&self, uri: &str) -> bool {
        self.clients.values().any(|c| c.open_docs.contains_key(uri))
    }

    pub fn diagnostics_for(&self, uri: &str) -> &[lsp::Diagnostic] {
        self.diagnostics
            .get(uri)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn set_diagnostics(&mut self, uri: String, diagnostics: Vec<lsp::Diagnostic>) {
        self.diagnostics.insert(uri, diagnostics);
    }

    /// Diff the wanted buffers against what the servers were told:
    /// open new ones, close vanished ones, debounce changes. Called
    /// every event-loop tick.
    pub fn sync(&mut self, docs: Vec<SyncDoc>) -> Vec<LspEffect> {
        let mut effects = Vec::new();
        if std::env::var_os("WAYPAD_DISABLE_LSP").is_some() {
            return effects;
        }
        if !self.allow_spawn {
            return effects;
        }
        let wanted: HashSet<&str> = docs.iter().map(|d| d.uri.as_str()).collect();
        // Close buffers that vanished (tab closed, saved elsewhere).
        let mut closed: Vec<String> = Vec::new();
        for client in self.clients.values_mut() {
            let gone: Vec<String> = client
                .open_docs
                .keys()
                .filter(|u| !wanted.contains(u.as_str()))
                .cloned()
                .collect();
            for uri in gone {
                client.close_doc(&uri);
                closed.push(uri);
            }
        }
        for uri in closed {
            self.diagnostics.remove(&uri);
            self.pending_change.remove(&uri);
        }

        for doc in &docs {
            let key = key_of(doc);
            if self.failed.contains(&key) {
                continue;
            }
            if !self.clients.contains_key(&key) {
                let wake_w = self.wake_w.as_ref().and_then(|f| f.try_clone().ok());
                match LspClient::spawn(
                    doc.server_name.clone(),
                    &doc.command,
                    &doc.root_uri,
                    &doc.root_name,
                    wake_w,
                ) {
                    Ok(client) => {
                        self.clients.insert(key.clone(), client);
                    }
                    Err(e) => {
                        self.failed.insert(key);
                        effects.push(LspEffect::Status(format!(
                            "LSP: cannot start {} ({e})",
                            doc.server_name
                        )));
                        continue;
                    }
                }
            }
            let Some(client) = self.clients.get_mut(&key) else {
                continue;
            };
            if !client.is_ready() {
                continue; // opened next round, once initialized
            }
            match client.open_docs.get(&doc.uri) {
                None => {
                    client.open_doc(&doc.uri, &doc.language_id, doc.revision, &doc.text);
                    self.pending_change.remove(&doc.uri);
                }
                Some(sent) if sent.revision != doc.revision => {
                    let first = *self
                        .pending_change
                        .entry(doc.uri.clone())
                        .or_insert_with(Instant::now);
                    if first.elapsed() >= SYNC_DEBOUNCE {
                        client.change_doc(&doc.uri, doc.revision, &doc.text);
                        self.pending_change.remove(&doc.uri);
                    }
                }
                Some(_) => {
                    self.pending_change.remove(&doc.uri);
                }
            }
        }
        effects
    }

    /// Drain finished messages into effects for the app layer.
    pub fn poll(&mut self) -> Vec<LspEffect> {
        let mut effects = Vec::new();
        let mut dead: Vec<ClientKey> = Vec::new();
        for (key, client) in self.clients.iter_mut() {
            for ev in client.poll_events() {
                match ev {
                    ClientEvent::Ready | ClientEvent::Definition(None) => {}
                    ClientEvent::Definition(Some(loc)) => {
                        effects.push(LspEffect::Definition(loc));
                    }
                    ClientEvent::References(locations) => {
                        effects.push(LspEffect::References(locations));
                    }
                    ClientEvent::Diagnostics { uri, diagnostics } => {
                        effects.push(LspEffect::Diagnostics { uri, diagnostics });
                    }
                    ClientEvent::Hover { anchor, text } => {
                        if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
                            effects.push(LspEffect::Hover { anchor, text });
                        }
                    }
                    ClientEvent::ShowMessage(text) => {
                        effects.push(LspEffect::Status(format!(
                            "LSP ({}): {}",
                            client.name, text
                        )));
                    }
                    ClientEvent::Dead => {
                        effects.push(LspEffect::Status(format!(
                            "LSP server {} exited",
                            client.name
                        )));
                        dead.push(key.clone());
                    }
                }
            }
        }
        for key in dead {
            self.failed.insert(key.clone());
            self.clients.remove(&key);
        }
        effects
    }

    pub fn request_hover(
        &mut self,
        uri: &str,
        line: u32,
        character: u32,
        anchor: (f64, f64),
    ) -> bool {
        self.clients
            .values_mut()
            .find(|c| c.open_docs.contains_key(uri))
            .map(|c| c.request_hover(uri, line, character, anchor))
            .unwrap_or(false)
    }

    pub fn request_definition(&mut self, uri: &str, line: u32, character: u32) -> bool {
        self.clients
            .values_mut()
            .find(|c| c.open_docs.contains_key(uri))
            .map(|c| c.request_definition(uri, line, character))
            .unwrap_or(false)
    }

    pub fn request_references(&mut self, uri: &str, line: u32, character: u32) -> bool {
        self.clients
            .values_mut()
            .find(|c| c.open_docs.contains_key(uri))
            .map(|c| c.request_references(uri, line, character))
            .unwrap_or(false)
    }

    pub fn send_did_save(&mut self, uri: &str) {
        for c in self.clients.values_mut() {
            c.save_doc(uri);
        }
    }

    /// Shut every server down politely (bounded) and forget all
    /// state, including cached spawn failures, so re-enabling LSP
    /// retries from scratch.
    pub fn shutdown_all(&mut self) {
        for client in self.clients.values_mut() {
            client.shutdown();
        }
        self.clients.clear();
        self.diagnostics.clear();
        self.pending_change.clear();
        self.failed.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAKE_SERVER: &str = r#"
import sys, json
def read_msg():
    headers = {}
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.strip()
        if not line:
            break
        k, v = line.decode().split(':', 1)
        headers[k.strip().lower()] = v.strip()
    n = int(headers.get('content-length', '0'))
    return json.loads(sys.stdin.buffer.read(n) or b'null')
def send(obj):
    b = json.dumps(obj).encode()
    sys.stdout.buffer.write(b'Content-Length: %d\r\n\r\n' % len(b) + b)
    sys.stdout.buffer.flush()
while True:
    m = read_msg()
    if m is None:
        break
    method, mid = m.get('method'), m.get('id')
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': mid, 'result': {'capabilities': {'hoverProvider': True, 'definitionProvider': True, 'textDocumentSync': 1}}})
    elif method in ('textDocument/didOpen', 'textDocument/didChange'):
        if method == 'textDocument/didOpen':
            td = m['params']['textDocument']
            uri, text = td['uri'], td['text']
        else:
            uri = m['params']['textDocument']['uri']
            text = m['params']['contentChanges'][0]['text']
        diags = []
        for i, line in enumerate(text.split('\n')):
            if 'BAD' in line:
                c = line.index('BAD')
                diags.append({'range': {'start': {'line': i, 'character': c}, 'end': {'line': i, 'character': c + 3}}, 'severity': 1, 'message': 'fake error', 'source': 'fake'})
        send({'jsonrpc': '2.0', 'method': 'textDocument/publishDiagnostics', 'params': {'uri': uri, 'diagnostics': diags}})
    elif method == 'textDocument/hover':
        send({'jsonrpc': '2.0', 'id': mid, 'result': {'contents': {'kind': 'markdown', 'value': 'fake **hover**'}}})
    elif method == 'textDocument/definition':
        send({'jsonrpc': '2.0', 'id': mid, 'result': {'uri': m['params']['textDocument']['uri'], 'range': {'start': {'line': 0, 'character': 0}, 'end': {'line': 0, 'character': 1}}}})
    elif method == 'textDocument/references':
        u = m['params']['textDocument']['uri']
        send({'jsonrpc': '2.0', 'id': mid, 'result': [
            {'uri': u, 'range': {'start': {'line': 0, 'character': 0}, 'end': {'line': 0, 'character': 3}}},
            {'uri': u, 'range': {'start': {'line': 1, 'character': 4}, 'end': {'line': 1, 'character': 7}}},
        ]})
    elif method == 'shutdown':
        send({'jsonrpc': '2.0', 'id': mid, 'result': None})
    elif method == 'exit':
        break
    elif mid is not None:
        send({'jsonrpc': '2.0', 'id': mid, 'result': None})
"#;

    fn wait_for<F: FnMut(&ClientEvent) -> bool>(
        client: &mut LspClient,
        what: &str,
        mut pred: F,
    ) -> ClientEvent {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            for ev in client.poll_events() {
                if pred(&ev) {
                    return ev;
                }
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn client_roundtrip_with_fake_server() {
        let Some(py) = lsp::find_on_path_in("python3", &std::env::var("PATH").unwrap_or_default())
        else {
            return; // no python3: nothing to drive the fake with
        };
        let dir = std::env::temp_dir().join(format!("waypad-lsp-fake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake_lsp.py");
        std::fs::write(&script, FAKE_SERVER).unwrap();
        let cmd = vec![
            py.to_string_lossy().into_owned(),
            script.to_string_lossy().into_owned(),
        ];
        let uri = "file:///tmp/x.rs";
        let mut client = LspClient::spawn("fake".into(), &cmd, "file:///tmp", "tmp", None).unwrap();
        wait_for(&mut client, "ready", |e| matches!(e, ClientEvent::Ready));
        client.open_doc(uri, "rust", 1, "ok line\nBAD line\n");
        // Diagnostics for the BAD line arrive as a notification.
        let ev = wait_for(&mut client, "diagnostics", |e| {
            matches!(e, ClientEvent::Diagnostics { .. })
        });
        match ev {
            ClientEvent::Diagnostics {
                uri: u,
                diagnostics,
            } => {
                assert_eq!(u, uri);
                assert_eq!(diagnostics.len(), 1);
                assert_eq!(diagnostics[0].start_line, 1);
                assert_eq!(diagnostics[0].message, "fake error");
            }
            _ => unreachable!(),
        }
        // Hover round-trips through the pending map.
        assert!(client.request_hover(uri, 1, 3, (10.0, 20.0)));
        let ev = wait_for(&mut client, "hover", |e| {
            matches!(e, ClientEvent::Hover { .. })
        });
        match ev {
            ClientEvent::Hover { anchor, text } => {
                assert_eq!(anchor, (10.0, 20.0));
                assert_eq!(text.as_deref(), Some("fake **hover**"));
            }
            _ => unreachable!(),
        }
        // Definition returns a location.
        assert!(client.request_definition(uri, 1, 3));
        let ev = wait_for(&mut client, "definition", |e| {
            matches!(e, ClientEvent::Definition(Some(_)))
        });
        match ev {
            ClientEvent::Definition(Some(loc)) => {
                assert_eq!(loc.uri, uri);
                assert_eq!(loc.line, 0);
            }
            _ => unreachable!(),
        }
        // References return every location, in server order.
        assert!(client.request_references(uri, 1, 3));
        let ev = wait_for(&mut client, "references", |e| {
            matches!(e, ClientEvent::References(_))
        });
        match ev {
            ClientEvent::References(locs) => {
                assert_eq!(locs.len(), 2);
                assert_eq!((locs[0].line, locs[0].character), (0, 0));
                assert_eq!((locs[1].line, locs[1].character), (1, 4));
            }
            _ => unreachable!(),
        }
        client.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hub_sync_open_change_close_with_fake_server() {
        let Some(py) = lsp::find_on_path_in("python3", &std::env::var("PATH").unwrap_or_default())
        else {
            return;
        };
        let dir = std::env::temp_dir().join(format!("waypad-lsp-hub-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake_lsp.py");
        std::fs::write(&script, FAKE_SERVER).unwrap();
        let command = vec![
            py.to_string_lossy().into_owned(),
            script.to_string_lossy().into_owned(),
        ];
        let uri = "file:///tmp/x.rs".to_string();
        let make_doc = |revision: u64, text: &str| SyncDoc {
            uri: uri.clone(),
            language_id: "rust".to_string(),
            root_uri: "file:///tmp".to_string(),
            root_name: "tmp".to_string(),
            command: command.clone(),
            server_name: "fake".to_string(),
            revision,
            text: text.to_string(),
        };
        // Pump sync+poll until `pred` accepts an effect (sync drives
        // spawning, opening, debounced changes; poll delivers).
        fn pump_until<F: FnMut(&LspEffect) -> bool>(
            hub: &mut LspHub,
            make: &dyn Fn() -> SyncDoc,
            what: &str,
            mut pred: F,
        ) -> LspEffect {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let _ = hub.sync(vec![make()]);
                for effect in hub.poll() {
                    if pred(&effect) {
                        return effect;
                    }
                }
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        let mut hub = LspHub::new();
        hub.allow_spawn = true;
        // didOpen publishes the BAD diagnostic.
        let effect = pump_until(
            &mut hub,
            &|| make_doc(1, "ok\nBAD now\n"),
            "open diagnostics",
            |e| matches!(e, LspEffect::Diagnostics { .. }),
        );
        match effect {
            LspEffect::Diagnostics {
                uri: u,
                diagnostics,
            } => {
                assert_eq!(u, uri);
                assert_eq!(diagnostics.len(), 1);
                assert_eq!(diagnostics[0].start_line, 1);
            }
            _ => unreachable!(),
        }
        assert!(hub.has_server_for(&uri));
        assert_eq!(hub.doc_sent_revision(&uri), Some(1));
        // Store converted diagnostics, then edit the BAD away: the
        // debounced didChange must produce a fresh (empty) publish.
        hub.set_diagnostics(
            uri.clone(),
            vec![lsp::Diagnostic {
                start: waypad_core::Pos::new(1, 0),
                end: waypad_core::Pos::new(1, 3),
                severity: lsp::Severity::Error,
                message: "fake error".into(),
                source: None,
            }],
        );
        let effect = pump_until(
            &mut hub,
            &|| make_doc(2, "all good\n"),
            "change diagnostics",
            |e| matches!(e, LspEffect::Diagnostics { diagnostics, .. } if diagnostics.is_empty()),
        );
        assert!(matches!(effect, LspEffect::Diagnostics { .. }));
        assert_eq!(hub.doc_sent_revision(&uri), Some(2));
        // Closing the last view sends didClose and drops diagnostics.
        let _ = hub.sync(vec![]);
        assert!(!hub.has_server_for(&uri));
        assert!(hub.diagnostics_for(&uri).is_empty());
        hub.shutdown_all();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
