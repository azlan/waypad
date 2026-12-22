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

use crate::session::Session;

/// XDG-derived locations, overridable for tests.
#[derive(Clone, Debug)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    pub fn discover() -> Self {
        let config_dir = std::env::var_os("WAYPAD_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("XDG_CONFIG_HOME").map(|x| PathBuf::from(x).join("waypad"))
            })
            .or_else(|| home().map(|h| h.join(".config").join("waypad")))
            .unwrap_or_else(|| PathBuf::from(".waypad-config"));
        let data_dir = std::env::var_os("WAYPAD_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("XDG_DATA_HOME").map(|x| PathBuf::from(x).join("waypad")))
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
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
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
    pub text: String,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Debug)]
pub struct Store {
    paths: Paths,
}

impl Store {
    pub fn new(paths: Paths) -> io::Result<Self> {
        fs::create_dir_all(&paths.config_dir)?;
        fs::create_dir_all(paths.backup_dir())?;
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

    // ---- buffer backups ----

    pub fn backup_name(id: &str) -> String {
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
        format!("{safe}.bak")
    }

    fn backup_path(&self, name: &str) -> PathBuf {
        self.paths.backup_dir().join(name)
    }

    /// Atomically write a buffer's text; returns the backup name.
    pub fn write_backup(&self, id: &str, text: &str) -> io::Result<String> {
        let name = Self::backup_name(id);
        atomic_write(&self.backup_path(&name), text.as_bytes())?;
        Ok(name)
    }

    pub fn read_backup(&self, name: &str) -> io::Result<String> {
        fs::read_to_string(self.backup_path(name))
    }

    pub fn remove_backup(&self, name: &str) -> io::Result<()> {
        match fs::remove_file(self.backup_path(name)) {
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
            if let Ok(text) = self.read_backup(&f.name) {
                out.push(Recovered {
                    name: f.name,
                    text,
                    modified: f.modified,
                });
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

/// Write `bytes` to a temp file next to `path`, fsync it, then
/// rename over the target: the file is always either the old or the
/// new content, never a torn write.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    let res = (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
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
            ..TabSession::default()
        });
        s.recent_files = vec!["/tmp/a.txt".into(), "/tmp/b.txt".into()];
        store.save_session(&s).unwrap();
        let loaded = store.load_session().unwrap();
        assert_eq!(loaded.panes.len(), 2);
        assert_eq!(loaded.layout.leaves(), vec![0, 1]);
        assert_eq!(loaded.panes[1].tabs[0].caret, (3, 7));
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
        assert_eq!(recovered[0].text, "lost tab");
        // Referenced backup untouched by recovery; cleanup removes
        // only the unreferenced one.
        assert_eq!(store.read_backup(&referenced).unwrap(), "tab a");
        assert_eq!(store.cleanup_backups(&keep), 1);
        assert_eq!(store.list_backups().unwrap().len(), 1);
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
    fn empty_session_file() {
        let store = Store::new(temp_paths("empty")).unwrap();
        let s = session_with_tab("x", None);
        store.save_session(&s).unwrap();
        let loaded = store.load_session().unwrap();
        assert_eq!(loaded.panes[0].tabs.len(), 1);
    }
}
