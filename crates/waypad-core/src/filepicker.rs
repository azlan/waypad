//! Minimal file-browser model behind the in-app open/save dialog.
//!
//! The frontend draws and routes clicks; all path logic (listing,
//! sorting, navigate, resolve typed text) lives here so it is unit
//! testable without a GUI.

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
}

#[derive(Debug)]
pub struct FilePicker {
    pub dir: PathBuf,
    /// `..` first (when there is a parent), then directories, then
    /// files, each group sorted case-insensitively by name.
    pub entries: Vec<Entry>,
    pub selected: Option<usize>,
    /// Directory could not be read (shown instead of the list).
    pub error: Option<String>,
}

impl FilePicker {
    /// Start in `dir`; a missing/non-directory path falls back to the
    /// home directory (then `/`).
    pub fn new(dir: PathBuf) -> Self {
        let dir = if dir.is_dir() {
            dir
        } else {
            home_dir().unwrap_or_else(|| PathBuf::from("/"))
        };
        let mut p = Self {
            dir,
            entries: Vec::new(),
            selected: None,
            error: None,
        };
        p.refresh();
        p
    }

    pub fn refresh(&mut self) {
        self.entries.clear();
        self.selected = None;
        self.error = None;
        if self.dir.parent().is_some() {
            self.entries.push(Entry {
                name: "..".into(),
                is_dir: true,
            });
        }
        match std::fs::read_dir(&self.dir) {
            Ok(rd) => {
                let mut items: Vec<Entry> = rd
                    .filter_map(|e| {
                        let e = e.ok()?;
                        let name = e.file_name().to_string_lossy().into_owned();
                        // Hidden files only clutter a minimal picker.
                        if name.starts_with('.') {
                            return None;
                        }
                        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                        Some(Entry { name, is_dir })
                    })
                    .collect();
                items.sort_by(|a, b| {
                    b.is_dir
                        .cmp(&a.is_dir)
                        .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                        .then_with(|| a.name.cmp(&b.name))
                });
                self.entries.extend(items);
            }
            Err(e) => self.error = Some(format!("{}: {e}", self.dir.display())),
        }
    }

    pub fn navigate(&mut self, dir: PathBuf) {
        self.dir = normalize(&dir);
        self.refresh();
    }

    pub fn up(&mut self) {
        if let Some(p) = self.dir.parent() {
            let p = p.to_path_buf();
            self.navigate(p);
        }
    }

    /// Activate entry `i`: a directory (or `..`) navigates and returns
    /// `None`; a file returns its full path.
    pub fn activate(&mut self, i: usize) -> Option<PathBuf> {
        let e = self.entries.get(i)?.clone();
        if e.name == ".." {
            self.up();
            return None;
        }
        let p = self.dir.join(&e.name);
        if e.is_dir {
            self.navigate(p);
            None
        } else {
            Some(p)
        }
    }

    /// Resolve typed text against the current dir: an existing
    /// directory navigates (returns `None`), anything else is the
    /// chosen file path.
    pub fn resolve(&mut self, text: &str) -> Option<PathBuf> {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let p = if Path::new(text).is_absolute() {
            PathBuf::from(text)
        } else {
            self.dir.join(text)
        };
        if p.is_dir() {
            self.navigate(p);
            None
        } else {
            Some(p)
        }
    }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Lexically clean a path: drop `.` and apply `..` to the previous
/// component (so navigating to `dir/..` shows `dir`'s parent, not a
/// path ending in `..`).
pub fn normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "waypad-picker-{tag}-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("b.txt"), "b").unwrap();
        std::fs::write(d.join("A.txt"), "a").unwrap();
        std::fs::write(d.join(".hidden"), "h").unwrap();
        d
    }

    #[test]
    fn lists_sorted_with_dirs_first_and_no_dotfiles() {
        let d = temp_dir("list");
        let p = FilePicker::new(d.clone());
        let names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["..", "sub", "A.txt", "b.txt"]);
        assert!(p.entries[1].is_dir);
        assert!(!p.entries[2].is_dir);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn activate_navigates_dirs_and_returns_files() {
        let d = temp_dir("act");
        let mut p = FilePicker::new(d.clone());
        // "sub" is the first real entry after "..".
        assert_eq!(p.activate(1), None);
        assert_eq!(p.dir, d.join("sub"));
        // ".." goes back up.
        assert_eq!(p.activate(0), None);
        assert_eq!(p.dir, d);
        // A file returns its path.
        let i = p.entries.iter().position(|e| e.name == "b.txt").unwrap();
        assert_eq!(p.activate(i), Some(d.join("b.txt")));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn resolve_navigates_existing_dirs_and_returns_paths() {
        let d = temp_dir("res");
        let mut p = FilePicker::new(d.clone());
        assert_eq!(p.resolve("sub"), None);
        assert_eq!(p.dir, d.join("sub"));
        assert_eq!(p.resolve(".."), None);
        assert_eq!(p.dir, d);
        // Redundant components are cleaned while navigating.
        assert_eq!(p.resolve("sub/../sub"), None);
        assert_eq!(p.dir, d.join("sub"));
        assert_eq!(p.resolve(".."), None);
        assert_eq!(p.dir, d);
        assert_eq!(p.resolve("new-file.txt"), Some(d.join("new-file.txt")));
        assert_eq!(p.resolve("  "), None);
        // Absolute paths are honoured.
        assert_eq!(p.resolve("/tmp/x.txt"), Some(PathBuf::from("/tmp/x.txt")));
        let _ = std::fs::remove_dir_all(d);
    }
}
