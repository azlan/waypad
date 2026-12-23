//! On-disk session and buffer-backup storage.
//!
//! Two artifacts cooperate so that nothing is ever lost:
//! - `session.json` (config dir): the serializable [`Session`] tree.
//! - one `<buffer-id>.bak` file per *modified* buffer (data dir),
//!   holding the full text, written atomically.
//!
//! Both are written from the same autosave tick, so a session's
//! backup references stay valid. Backups that no session references
//! are treated as crash leftovers and recovered as unsaved tabs on
//! the next start (never silently deleted at startup).

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::session::{Session, WindowState};

/// XDG-derived locations, overridable for tests.
#[derive(Clone, Debug)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    pub fn discover() -> Self {
        let env_nonempty = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty());
        let config_dir = env_nonempty("WAYPAD_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                env_nonempty("XDG_CONFIG_HOME").map(|x| PathBuf::from(x).join("waypad"))
            })
            .or_else(|| home().map(|h| h.join(".config").join("waypad")))
            .unwrap_or_else(|| PathBuf::from(".waypad-config"));
        let data_dir = env_nonempty("WAYPAD_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| env_nonempty("XDG_DATA_HOME").map(|x| PathBuf::from(x).join("waypad")))
            .or_else(|| home().map(|h| h.join(".local").join("share").join("waypad")))
            .unwrap_or_else(|| PathBuf::from(".waypad-data"));
        Self {
            config_dir,
            data_dir,
        }
    }

    /// Isolated paths rooted at `root` (tests, portable mode).
    pub fn at(root: &Path) -> Self {
        Self {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
        }
    }

    pub fn session_file(&self) -> PathBuf {
        self.config_dir.join("session.json")
    }

    pub fn backup_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    /// Per-window slot files for multi-window launches: one
    /// `WindowState` JSON per extra window (the first window keeps
    /// using `session.json`).
    pub fn windows_dir(&self) -> PathBuf {
        self.config_dir.join("windows")
    }
}

/// File-name-safe rendering of an id (buffer ids, window ids).
fn sanitize_id(id: &str) -> String {
    let mut safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe.is_empty() {
        safe.push_str("buffer");
    }
    safe
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Restrict a waypad-owned state directory to the user.
#[cfg(unix)]
fn private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if fs::metadata(path)?.is_dir() {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn private_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[derive(Clone, Debug)]
pub struct BackupFile {
    pub name: String,
    pub modified: Option<SystemTime>,
    pub len: u64,
}

#[derive(Clone, Debug)]
pub struct Recovered {
    pub name: String,
    /// Backup bytes: UTF-8 document text, or a piece journal (see
    /// `piece_table::JOURNAL_MAGIC`).
    pub data: Vec<u8>,
    pub modified: Option<SystemTime>,
    /// The owning session's tab record, when there is one: a
    /// recovered buffer keeps its path, title and encoding instead of
    /// coming back anonymous. A journal needs the path to replay.
    pub tab: Option<crate::session::TabSession>,
    /// Dead instance namespace this item came from. The caller drops
    /// the namespace only after every item from it was consumed.
    pub origin_pid: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Store {
    paths: Paths,
}

impl Store {
    pub fn new(paths: Paths) -> io::Result<Self> {
        fs::create_dir_all(&paths.config_dir)?;
        fs::create_dir_all(paths.backup_dir())?;
        private_dir(&paths.config_dir)?;
        private_dir(&paths.data_dir)?;
        private_dir(&paths.backup_dir())?;
        Ok(Self { paths })
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// Exclusive lock for the session state. Returns `None` when
    /// another waypad instance already owns it (that instance must
    /// keep persistence to itself).
    pub fn acquire_lock(&self) -> Option<File> {
        let path = self.paths.config_dir.join("session.lock");
        let f = File::create(&path).ok()?;
        match f.try_lock() {
            Ok(()) => Some(f),
            Err(_) => None,
        }
    }

    /// A Store rooted at this base's per-PID namespace: used by a
    /// second concurrent instance that must not touch the owner's
    /// session or backups.
    pub fn instance(&self, pid: u32) -> Store {
        let base = &self.paths;
        let dir = pid.to_string();
        Store {
            paths: Paths {
                config_dir: base.config_dir.join("instances").join(&dir),
                data_dir: base.data_dir.join("instances").join(&dir),
            },
        }
    }

    /// PIDs that have (or had) an instance namespace, from both roots.
    pub fn instance_pids(&self) -> Vec<u32> {
        let mut set = std::collections::BTreeSet::new();
        for root in [
            self.paths.config_dir.join("instances"),
            self.paths.data_dir.join("instances"),
        ] {
            if let Ok(rd) = fs::read_dir(root) {
                for e in rd.flatten() {
                    if let Some(name) = e.file_name().to_str() {
                        if let Ok(pid) = name.parse::<u32>() {
                            set.insert(pid);
                        }
                    }
                }
            }
        }
        set.into_iter().collect()
    }

    /// Is `pid` a running waypad process? `/proc/<pid>` alone can be a
    /// recycled pid (the original window died and the kernel gave the
    /// number to something else), which would make a dead slot look
    /// alive forever; the process name must look like ours too.
    pub fn process_alive(pid: u32) -> bool {
        let procfs = Path::new("/proc");
        if !procfs.exists() {
            // Cannot tell: keep the data.
            return true;
        }
        let dir = procfs.join(pid.to_string());
        if !dir.exists() {
            return false;
        }
        // An unreaped zombie still exists and keeps the old comm name:
        // treat it as dead instead of a live sibling window.
        if let Ok(stat) = fs::read_to_string(dir.join("stat")) {
            if let Some(close) = stat.rfind(')') {
                if let Some(state) = stat[close + 1..].trim_start().chars().next() {
                    if state == 'Z' || state == 'X' {
                        return false;
                    }
                }
            }
        }
        if let Ok(comm) = fs::read_to_string(dir.join("comm")) {
            let comm = comm.trim();
            if comm.starts_with("waypad") {
                return true;
            }
        }
        match fs::read_link(dir.join("exe")) {
            Ok(exe) => exe
                .file_name()
                .map(|n| n.to_string_lossy().starts_with("waypad"))
                .unwrap_or(false),
            // Unreadable (other user): trust the pid exists rather
            // than dropping someone's window state.
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => true,
            Err(_) => false,
        }
    }

    /// Recover buffers left behind by instances that died without a
    /// clean exit (their namespace is still on disk). The instance's
    /// own session tells what each backup was (path, title, journal),
    /// so its tabs come back with their identity. The caller removes
    /// each returned item's namespace (`cleanup_dead_instance`) only
    /// once every item from that instance was consumed; a failed read
    /// leaves the namespace intact and marks items without an origin.
    pub fn recover_dead_instances(&self) -> Vec<Recovered> {
        let mut out = Vec::new();
        for pid in self.instance_pids() {
            if Self::process_alive(pid) {
                continue;
            }
            let inst = self.instance(pid);
            let mut known: std::collections::HashMap<String, crate::session::TabSession> =
                std::collections::HashMap::new();
            let had_session = inst.paths.session_file().exists();
            let session = inst.load_session();
            let broken_session = had_session && session.is_none();
            if let Some(s) = &session {
                for pane in &s.panes {
                    for tab in &pane.tabs {
                        if let Some(b) = &tab.backup {
                            known.insert(b.clone(), tab.clone());
                        }
                    }
                }
            }
            let list = match inst.list_backups() {
                Ok(l) => l,
                Err(_) => continue,
            };
            if list.is_empty() {
                if !broken_session {
                    let _ = inst.cleanup_instance();
                }
                continue;
            }
            let mut items = Vec::new();
            let mut failed = false;
            for f in list {
                match inst.read_backup_bytes(&f.name) {
                    Ok(data) => {
                        items.push(Recovered {
                            name: f.name.clone(),
                            data,
                            modified: f.modified,
                            tab: known.get(&f.name).cloned(),
                            origin_pid: Some(pid),
                        });
                    }
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            if failed {
                // Keep the whole namespace: a backup could not be read.
                for r in items.iter_mut() {
                    r.origin_pid = None;
                }
            }
            out.extend(items);
        }
        out
    }

    /// Remove a dead instance's namespace after all its recovered
    /// buffers were successfully turned into tabs.
    pub fn cleanup_dead_instance(&self, pid: u32) -> io::Result<()> {
        self.instance(pid).cleanup_instance()
    }

    /// Drop one consumed backup from a dead instance namespace.
    pub fn remove_dead_backup(&self, pid: u32, name: &str) -> io::Result<()> {
        self.instance(pid).remove_backup(name)
    }

    /// Remove this namespace (called on a clean exit of an instance).
    pub fn cleanup_instance(&self) -> io::Result<()> {
        for dir in [&self.paths.config_dir, &self.paths.data_dir] {
            match fs::remove_dir_all(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    // ---- session ----

    pub fn load_session(&self) -> Option<Session> {
        let path = self.paths.session_file();
        let text = fs::read_to_string(&path).ok()?;
        match serde_json::from_str::<Session>(&text) {
            Ok(s) => Some(s.sanitize()),
            Err(_) => {
                // Keep the unreadable file as evidence instead of
                // letting the next save overwrite it.
                let _ = fs::rename(&path, path.with_extension("json.bad"));
                None
            }
        }
    }

    pub fn save_session(&self, session: &Session) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(session)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write(&self.paths.session_file(), &json)
    }

    pub fn session_mtime(&self) -> Option<SystemTime> {
        fs::metadata(self.paths.session_file())
            .and_then(|m| m.modified())
            .ok()
    }

    // ---- per-window slots (multi-window) ----

    fn window_state_path(&self, id: &str) -> PathBuf {
        self.paths
            .windows_dir()
            .join(format!("{}.json", sanitize_id(id)))
    }

    fn window_pid_path(&self, id: &str) -> PathBuf {
        self.paths
            .windows_dir()
            .join(format!("{}.pid", sanitize_id(id)))
    }

    /// Atomically save one window's slot file.
    pub fn save_window_state(&self, state: &WindowState) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let _ = fs::create_dir_all(self.paths.windows_dir());
        let _ = private_dir(&self.paths.windows_dir());
        atomic_write(&self.window_state_path(&state.id), &json)
    }

    pub fn load_window_state(&self, id: &str) -> Option<WindowState> {
        let text = fs::read_to_string(self.window_state_path(id)).ok()?;
        serde_json::from_str::<WindowState>(&text)
            .ok()
            .map(|w| w.sanitize())
    }

    /// All slot files, sorted by file name (stable across launches).
    /// Unreadable files are skipped rather than treated as fatal:
    /// losing one window's layout must not lose the others.
    pub fn load_window_states(&self) -> Vec<WindowState> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(self.paths.windows_dir()) {
            let mut names: Vec<String> = rd
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".json"))
                .collect();
            names.sort();
            for name in names {
                if let Ok(text) = fs::read_to_string(self.paths.windows_dir().join(&name)) {
                    if let Ok(w) = serde_json::from_str::<WindowState>(&text) {
                        out.push(w.sanitize());
                    }
                }
            }
        }
        out
    }

    pub fn remove_window_state(&self, id: &str) {
        let _ = fs::remove_file(self.window_state_path(id));
        self.clear_window_pid(id);
    }

    /// Record the pid of the process showing window `id`, so siblings
    /// can find (and, on Exit, signal) each other, and a relauncher
    /// can tell a still-running window from one that needs restoring.
    pub fn write_window_pid(&self, id: &str, pid: u32) -> io::Result<()> {
        let _ = fs::create_dir_all(self.paths.windows_dir());
        let _ = private_dir(&self.paths.windows_dir());
        atomic_write(&self.window_pid_path(id), format!("{pid}\n").as_bytes())
    }

    pub fn clear_window_pid(&self, id: &str) {
        let _ = fs::remove_file(self.window_pid_path(id));
    }

    /// `(window id, pid)` for every registered window process.
    pub fn window_pids(&self) -> Vec<(String, u32)> {
        let mut out = Vec::new();
        if let Ok(rd) = fs::read_dir(self.paths.windows_dir()) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if let Some(id) = name.strip_suffix(".pid") {
                    if let Ok(text) = fs::read_to_string(e.path()) {
                        if let Ok(pid) = text.trim().parse::<u32>() {
                            out.push((id.to_string(), pid));
                        }
                    }
                }
            }
        }
        out.sort();
        out
    }

    /// True when window `id` has a registered, still-running process.
    pub fn window_alive(&self, id: &str) -> bool {
        let Ok(text) = fs::read_to_string(self.window_pid_path(id)) else {
            return false;
        };
        match text.trim().parse::<u32>() {
            Ok(pid) => Self::process_alive(pid),
            Err(_) => false,
        }
    }

    // ---- buffer backups ----

    pub fn backup_name(id: &str) -> String {
        format!("{}.bak", sanitize_id(id))
    }

    fn backup_path(&self, name: &str) -> PathBuf {
        self.paths.backup_dir().join(name)
    }

    /// A backup name from a session/JSON file must stay a plain file
    /// name inside the backup directory (no traversal or absolute
    /// path) and end in `.bak`.
    fn checked_backup_path(&self, name: &str) -> io::Result<PathBuf> {
        let valid = !name.is_empty()
            && name != "."
            && name != ".."
            && name.ends_with(".bak")
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains('\0');
        if !valid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid backup name",
            ));
        }
        Ok(self.backup_path(name))
    }

    /// Atomically write a buffer's text; returns the backup name.
    pub fn write_backup(&self, id: &str, text: &str) -> io::Result<String> {
        let name = Self::backup_name(id);
        atomic_write(&self.backup_path(&name), text.as_bytes())?;
        Ok(name)
    }

    /// Atomic streaming backup write (the writer never builds the whole
    /// document as one buffer).
    pub fn write_backup_with(
        &self,
        id: &str,
        fill: impl FnOnce(&mut File) -> io::Result<()>,
    ) -> io::Result<String> {
        let name = Self::backup_name(id);
        atomic_write_with(&self.backup_path(&name), fill)?;
        Ok(name)
    }

    pub fn read_backup(&self, name: &str) -> io::Result<String> {
        fs::read_to_string(self.checked_backup_path(name)?)
    }

    /// Raw backup bytes (journal backups are binary; see
    /// `piece_table::JOURNAL_MAGIC`).
    pub fn read_backup_bytes(&self, name: &str) -> io::Result<Vec<u8>> {
        fs::read(self.checked_backup_path(name)?)
    }

    pub fn remove_backup(&self, name: &str) -> io::Result<()> {
        match fs::remove_file(self.checked_backup_path(name)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub fn list_backups(&self) -> io::Result<Vec<BackupFile>> {
        let mut out = Vec::new();
        let dir = match fs::read_dir(self.paths.backup_dir()) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e),
        };
        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("bak") {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let meta = entry.metadata().ok();
            out.push(BackupFile {
                name: name.to_string(),
                modified: meta.as_ref().and_then(|m| m.modified().ok()),
                len: meta.as_ref().map(|m| m.len()).unwrap_or(0),
            });
        }
        out.sort_by_key(|f| std::cmp::Reverse(f.modified));
        Ok(out)
    }

    /// Backups not referenced by the current session are crash
    /// leftovers: recover them (newest first) instead of deleting
    /// them. Call after a clean session save/exit with
    /// `cleanup_backups` to trim what is really gone.
    pub fn recover_orphans(&self, referenced: &HashSet<String>) -> io::Result<Vec<Recovered>> {
        let mut out = Vec::new();
        for f in self.list_backups()? {
            if referenced.contains(&f.name) {
                continue;
            }
            // Journals are skipped for the same reason as in
            // `recover_orphans`: without the original file they
            // cannot become a text tab.
            if let Ok(bytes) = self.read_backup_bytes(&f.name) {
                if bytes.starts_with(crate::piece_table::JOURNAL_MAGIC) {
                    continue;
                }
                if String::from_utf8(bytes.clone()).is_ok() {
                    out.push(Recovered {
                        name: f.name,
                        data: bytes,
                        modified: f.modified,
                        tab: None,
                        origin_pid: None,
                    });
                }
            }
        }
        Ok(out)
    }

    /// Delete every backup not in `keep` (safe only right after a
    /// session save that lists all live buffers).
    pub fn cleanup_backups(&self, keep: &HashSet<String>) -> usize {
        let mut removed = 0;
        if let Ok(list) = self.list_backups() {
            for f in list {
                if !keep.contains(&f.name) && self.remove_backup(&f.name).is_ok() {
                    removed += 1;
                }
            }
        }
        removed
    }
}

/// Write `bytes` atomically (see [`atomic_write_with`]).
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_with(path, |f| f.write_all(bytes))
}

/// Distinguishes concurrent temp files from one process (a pid alone
/// would collide when two writes to the same target overlap).
static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Fill a temp file next to `path` with `fill`, fsync it, then rename
/// over the target: the file is always either the old or the new
/// content, never a torn write. Streaming callers write piece by piece.
pub fn atomic_write_with(
    path: &Path,
    fill: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let mut tmp = None;
    let mut opened = None;
    for _ in 0..1024 {
        let candidate = dir.join(format!(
            ".{name}.tmp-{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(f) => {
                tmp = Some(candidate);
                opened = Some(f);
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let (tmp, mut f) = match (tmp, opened) {
        (Some(t), Some(f)) => (t, f),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "cannot create atomic temp file",
            ))
        }
    };
    let res = (|| {
        fill(&mut f)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{SplitDir, TabSession};

    fn temp_paths(tag: &str) -> Paths {
        let dir = std::env::temp_dir().join(format!(
            "waypad-test-{tag}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        Paths::at(&dir)
    }

    fn session_with_tab(id: &str, backup: Option<&str>) -> Session {
        let mut s = Session::default();
        s.panes[0].tabs.push(TabSession {
            id: id.into(),
            backup: backup.map(|b| b.to_string()),
            dirty: backup.is_some(),
            ..TabSession::default()
        });
        s
    }

    #[test]
    fn session_roundtrip() {
        let paths = temp_paths("session");
        let store = Store::new(paths).unwrap();
        let mut s = Session::default();
        s.split(0, SplitDir::Column);
        s.panes[1].tabs.push(TabSession {
            id: "buf-1".into(),
            title: "hello".into(),
            caret: (3, 7),
            readonly: true,
            ..TabSession::default()
        });
        s.recent_files = vec!["/tmp/a.txt".into(), "/tmp/b.txt".into()];
        store.save_session(&s).unwrap();
        let loaded = store.load_session().unwrap();
        assert_eq!(loaded.panes.len(), 2);
        assert_eq!(loaded.layout.leaves(), vec![0, 1]);
        assert_eq!(loaded.panes[1].tabs[0].caret, (3, 7));
        assert!(loaded.panes[1].tabs[0].readonly);
        assert_eq!(loaded.active_pane, 1);
        assert_eq!(loaded.recent_files.len(), 2);
    }

    #[test]
    fn corrupt_session_is_kept_as_bad() {
        let paths = temp_paths("corrupt");
        let store = Store::new(paths.clone()).unwrap();
        fs::write(paths.session_file(), b"{not json").unwrap();
        assert!(store.load_session().is_none());
        assert!(paths.config_dir.join("session.json.bad").exists());
    }

    #[test]
    fn backup_lifecycle() {
        let store = Store::new(temp_paths("backup")).unwrap();
        let name = store.write_backup("buf/1", "hello\nworld").unwrap();
        assert_eq!(name, "buf_1.bak");
        assert_eq!(store.read_backup(&name).unwrap(), "hello\nworld");
        assert_eq!(store.list_backups().unwrap().len(), 1);
        store.remove_backup(&name).unwrap();
        assert!(store.list_backups().unwrap().is_empty());
        // Removing a missing backup is not an error.
        store.remove_backup(&name).unwrap();
    }

    #[test]
    fn orphan_recovery_and_cleanup() {
        let store = Store::new(temp_paths("orphans")).unwrap();
        let referenced = store.write_backup("a", "tab a").unwrap();
        let orphan = store.write_backup("b", "lost tab").unwrap();
        let keep: HashSet<String> = [referenced.clone()].into_iter().collect();
        let recovered = store.recover_orphans(&keep).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].name, orphan);
        assert_eq!(recovered[0].data, b"lost tab");
        // Referenced backup untouched by recovery; cleanup removes
        // only the unreferenced one.
        assert_eq!(store.read_backup(&referenced).unwrap(), "tab a");
        assert_eq!(store.cleanup_backups(&keep), 1);
        assert_eq!(store.list_backups().unwrap().len(), 1);
    }

    #[test]
    fn orphan_recovery_skips_journal_backups() {
        // A journal orphan cannot become a text tab (it needs its
        // original file); recovery must skip it, not surface the
        // journal bytes as document text.
        let store = Store::new(temp_paths("orphanjournal")).unwrap();
        let mut journal = crate::piece_table::JOURNAL_MAGIC.to_vec();
        journal.extend_from_slice(b"\x01\x02not-text");
        let name = Store::backup_name("j");
        atomic_write(&store.backup_path(&name), &journal).unwrap();
        let recovered = store.recover_orphans(&HashSet::new()).unwrap();
        assert!(
            recovered.is_empty(),
            "journal orphan skipped: {recovered:?}"
        );
    }

    #[test]
    fn instance_namespaces_are_separate() {
        let base = Store::new(temp_paths("inst")).unwrap();
        let other = base.instance(4242);
        let n1 = base.write_backup("a", "base text").unwrap();
        let n2 = other.write_backup("a", "other text").unwrap();
        assert_eq!(n1, n2); // same buffer id, different namespace
        assert_eq!(base.read_backup(&n1).unwrap(), "base text");
        assert_eq!(other.read_backup(&n2).unwrap(), "other text");
        // Sessions do not collide either.
        base.save_session(&session_with_tab("x", None)).unwrap();
        assert!(other.load_session().is_none());
    }

    #[test]
    fn dead_instance_recovery() {
        let base = Store::new(temp_paths("dead")).unwrap();
        let dead = base.instance(999_999_999);
        let name = dead.write_backup("x", "lost text").unwrap();
        // The dead instance's own session says what that backup was.
        let mut s = Session::default();
        s.panes[0].tabs.push(TabSession {
            id: "x".into(),
            path: Some("/tmp/lost.txt".into()),
            title: "lost.txt".into(),
            backup: Some(name),
            dirty: true,
            ..TabSession::default()
        });
        dead.save_session(&s).unwrap();
        let rec = base.recover_dead_instances();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].data, b"lost text");
        let tab = rec[0].tab.as_ref().expect("identity from the dead session");
        assert_eq!(tab.path.as_deref(), Some("/tmp/lost.txt"));
        assert_eq!(tab.title, "lost.txt");
        assert_eq!(rec[0].origin_pid, Some(999_999_999));
        // The namespace stays until the caller consumed its items.
        assert!(dead.paths.config_dir.exists());
        base.cleanup_dead_instance(999_999_999).unwrap();
        assert!(!dead.paths.config_dir.exists());
        // Namespace removed: nothing left to recover.
        assert!(base.recover_dead_instances().is_empty());
        // A live instance is left alone.
        let live = base.instance(std::process::id());
        live.write_backup("y", "live").unwrap();
        assert!(base.recover_dead_instances().is_empty());
        assert_eq!(live.read_backup(&Store::backup_name("y")).unwrap(), "live");
        live.cleanup_instance().unwrap();
        assert!(!live.paths.config_dir.exists());
    }

    #[test]
    fn backup_names_cannot_escape_the_backup_dir() {
        let store = Store::new(temp_paths("backupnames")).unwrap();
        let outside = store.paths.backup_dir().join("..").join("secret.bak");
        fs::write(&outside, "secret").unwrap();
        for bad in [
            "../secret.bak",
            "/etc/passwd",
            "..",
            ".",
            "a/b.bak",
            "noext",
            "",
        ] {
            assert!(store.read_backup(bad).is_err(), "read {bad:?}");
            assert!(store.read_backup_bytes(bad).is_err(), "bytes {bad:?}");
            assert!(store.remove_backup(bad).is_err(), "remove {bad:?}");
        }
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
    }

    #[cfg(unix)]
    #[test]
    fn state_dirs_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let store = Store::new(temp_paths("private")).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&store.paths.config_dir), 0o700);
        assert_eq!(mode(&store.paths.data_dir), 0o700);
        assert_eq!(mode(&store.paths.backup_dir()), 0o700);
        store.save_session(&Session::default()).unwrap();
        assert_eq!(mode(&store.paths.session_file()), 0o600);
        let b = store.write_backup("b", "secret text").unwrap();
        assert_eq!(mode(&store.backup_path(&b)), 0o600);
        store.save_window_state(&WindowState::new("w1")).unwrap();
        assert_eq!(mode(&store.paths.windows_dir()), 0o700);
        assert_eq!(mode(&store.window_state_path("w1")), 0o600);
    }

    #[test]
    fn empty_env_overrides_fall_back_to_defaults() {
        let keys = [
            "WAYPAD_CONFIG_DIR",
            "XDG_CONFIG_HOME",
            "WAYPAD_DATA_DIR",
            "XDG_DATA_HOME",
            "HOME",
        ];
        let old: Vec<_> = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        for k in keys {
            std::env::set_var(k, "");
        }
        std::env::set_var("HOME", "/tmp/waypad-home-check");
        let p = Paths::discover();
        assert_eq!(
            p.config_dir,
            PathBuf::from("/tmp/waypad-home-check/.config/waypad")
        );
        assert_eq!(
            p.data_dir,
            PathBuf::from("/tmp/waypad-home-check/.local/share/waypad")
        );
        for (k, v) in old {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn zombie_waypad_process_is_not_alive() {
        use std::process::{Command, Stdio};
        let exe = std::env::current_exe().unwrap();
        let is_waypad = exe
            .file_name()
            .map(|n| n.to_string_lossy().starts_with("waypad"))
            .unwrap_or(false);
        if !is_waypad {
            return;
        }
        let Ok(mut child) = Command::new(&exe)
            .arg("--list")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        let pid = child.id();
        let mut saw_zombie = false;
        for _ in 0..200 {
            if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
                if let Some(close) = stat.rfind(')') {
                    if stat[close + 1..].trim_start().starts_with('Z') {
                        saw_zombie = true;
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let alive = Store::process_alive(pid);
        let _ = child.wait();
        assert!(saw_zombie, "child did not become a zombie");
        assert!(!alive, "zombie waypad treated as live");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_temp_cannot_follow_symlink() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("waypad-atomic-sym-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("target.txt");
        fs::write(&path, b"original").unwrap();
        // Pre-create the first temp names as symlinks to a victim; the
        // create_new loop must skip them and leave the victim alone.
        let victim = root.join("victim.txt");
        fs::write(&victim, b"victim").unwrap();
        for _ in 0..4 {
            // Any counter value: create many plausible temp symlinks.
            let c = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp = root.join(format!(
                ".target.txt.tmp-{}-{}",
                std::process::id(),
                c + 1
            ));
            let _ = symlink(&victim, tmp);
        }
        atomic_write(&path, b"new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "victim");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn atomic_write_replaces() {
        let root = std::env::temp_dir().join(format!("waypad-atomic-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("x.txt");
        fs::write(&path, b"old").unwrap();
        atomic_write(&path, b"new content").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new content");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn window_slots_roundtrip_and_pids() {
        let store = Store::new(temp_paths("winslots")).unwrap();
        let mut a = WindowState::new("win-a");
        a.window.width = 800;
        let mut b = WindowState::new("win-b");
        b.window.width = 900;
        store.save_window_state(&b).unwrap();
        store.save_window_state(&a).unwrap();
        // Sorted by file name regardless of save order.
        let loaded = store.load_window_states();
        assert_eq!(
            loaded.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
            vec!["win-a", "win-b"]
        );
        assert_eq!(store.load_window_state("win-a").unwrap().window.width, 800);
        assert!(store.load_window_state("win-missing").is_none());
        // Pid registry: live self, dead stranger, clear removes.
        store.write_window_pid("win-a", std::process::id()).unwrap();
        store.write_window_pid("win-b", 999_999_999).unwrap();
        let pids = store.window_pids();
        assert_eq!(pids.len(), 2);
        assert!(store.window_alive("win-a"));
        assert!(!store.window_alive("win-b"));
        assert!(!store.window_alive("win-none"));
        store.clear_window_pid("win-a");
        assert!(!store.window_alive("win-a"));
        // Removing a slot removes its pid file too.
        store.remove_window_state("win-b");
        assert!(store.load_window_state("win-b").is_none());
        assert_eq!(store.window_pids().len(), 0);
    }

    #[test]
    fn empty_session_file() {
        let store = Store::new(temp_paths("empty")).unwrap();
        let s = session_with_tab("x", None);
        store.save_session(&s).unwrap();
        let loaded = store.load_session().unwrap();
        assert_eq!(loaded.panes[0].tabs.len(), 1);
    }
}
