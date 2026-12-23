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
    /// File size in bytes (0 for directories and unknown sizes).
    pub size: u64,
}

/// Column the picker entries are sorted by.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortField {
    Name,
    Size,
}

/// Name comparison: case-insensitive first, then case-sensitive so
/// the order stays deterministic for names differing only by case.
fn name_cmp(a: &Entry, b: &Entry) -> std::cmp::Ordering {
    a.name
        .to_lowercase()
        .cmp(&b.name.to_lowercase())
        .then_with(|| a.name.cmp(&b.name))
}

/// Directories always come first; within a group the chosen field
/// decides (in the chosen direction), name breaks ties.
fn entry_cmp(field: SortField, ascending: bool, a: &Entry, b: &Entry) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    b.is_dir.cmp(&a.is_dir).then_with(|| match field {
        SortField::Name => {
            let c = name_cmp(a, b);
            if ascending {
                c
            } else {
                c.reverse()
            }
        }
        SortField::Size => {
            let c = a.size.cmp(&b.size);
            let c = if ascending { c } else { c.reverse() };
            if c == Ordering::Equal {
                // Size ties (and every directory, whose size is 0)
                // fall back to name order.
                name_cmp(a, b)
            } else {
                c
            }
        }
    })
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
    /// Active sort column and direction. `None` (the default) keeps
    /// the raw directory order: entries are unsorted until the user
    /// picks a column in the picker header.
    pub sort_field: Option<SortField>,
    pub sort_ascending: bool,
}

impl FilePicker {
    /// Start in `dir`; a missing/non-directory path falls back to the
    /// home directory (then `/`).
    pub fn new(dir: PathBuf) -> Self {
        let dir = if dir.is_dir() {
            dir.canonicalize().unwrap_or(dir)
        } else {
            home_dir()
                .map(|h| h.canonicalize().unwrap_or(h))
                .unwrap_or_else(|| PathBuf::from("/"))
        };
        let mut p = Self {
            dir,
            entries: Vec::new(),
            selected: None,
            error: None,
            sort_field: None,
            sort_ascending: true,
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
                size: 0,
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
                        // No stat per entry here: a 4000-file dir
                        // costs tens of ms. Sizes are filled lazily
                        // (see `set_sort` and the picker drawing).
                        Some(Entry {
                            name,
                            is_dir,
                            size: 0,
                        })
                    })
                    .collect();
                if self.sort_field == Some(SortField::Size) {
                    for e in &mut items {
                        if !e.is_dir {
                            e.size = std::fs::metadata(self.dir.join(&e.name))
                                .map(|m| m.len())
                                .unwrap_or(0);
                        }
                    }
                }
                if let Some(field) = self.sort_field {
                    let ascending = self.sort_ascending;
                    items.sort_by(|a, b| entry_cmp(field, ascending, a, b));
                }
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

    /// Sort by `field`: picking a new column sorts ascending,
    /// picking the active column again flips the direction. The
    /// selection follows its entry to the new position.
    pub fn set_sort(&mut self, field: SortField) {
        if field == SortField::Size {
            // Sizes were skipped while listing: one stat pass, only
            // when the user actually asks to sort by size.
            for e in &mut self.entries {
                if !e.is_dir {
                    e.size = std::fs::metadata(self.dir.join(&e.name))
                        .map(|m| m.len())
                        .unwrap_or(0);
                }
            }
        }
        if self.sort_field == Some(field) {
            self.sort_ascending = !self.sort_ascending;
        } else {
            self.sort_field = Some(field);
            self.sort_ascending = true;
        }
        self.resort();
    }

    fn resort(&mut self) {
        let Some(field) = self.sort_field else {
            return;
        };
        let ascending = self.sort_ascending;
        let selected = self.selected.and_then(|i| self.entries.get(i).cloned());
        // ".." is a pseudo-entry, not part of the ordering.
        let skip = usize::from(
            self.entries
                .first()
                .is_some_and(|e| e.name == ".." && e.is_dir),
        );
        self.entries[skip..].sort_by(|a, b| entry_cmp(field, ascending, a, b));
        self.selected = selected.and_then(|e| self.entries.iter().position(|x| *x == e));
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
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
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
    fn lists_entries_with_sizes_and_no_dotfiles() {
        let d = temp_dir("list");
        let p = FilePicker::new(d.clone());
        // Default is unsorted (raw directory order): compare as a set.
        let mut names: Vec<&str> = p.entries.iter().map(|e| e.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["..", "A.txt", "b.txt", "sub"]);
        assert_eq!(p.sort_field, None);
        // Sizes are lazily filled: zero until a Size sort asks.
        let size = |p: &FilePicker, n: &str| p.entries.iter().find(|e| e.name == n).unwrap().size;
        assert_eq!(size(&p, "b.txt"), 0);
        let mut p = p;
        p.set_sort(SortField::Size);
        assert_eq!(size(&p, "b.txt"), 1);
        assert_eq!(size(&p, "A.txt"), 1);
        assert!(p.entries.iter().find(|e| e.name == "sub").unwrap().is_dir);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn sorts_by_name_and_size_on_request() {
        let d = temp_dir("sort");
        std::fs::write(d.join("big.txt"), "0123456789").unwrap();
        std::fs::write(d.join("mid.txt"), "012345").unwrap();
        std::fs::write(d.join("small.txt"), "012").unwrap();
        let mut p = FilePicker::new(d.clone());
        let names = |p: &FilePicker| p.entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
        // By name: directories first, then alphabetical(.. pinned).
        p.set_sort(SortField::Name);
        assert_eq!(
            names(&p),
            vec![
                "..",
                "sub",
                "A.txt",
                "b.txt",
                "big.txt",
                "mid.txt",
                "small.txt"
            ]
        );
        // Same column again flips direction (dirs still first).
        p.set_sort(SortField::Name);
        assert_eq!(
            names(&p),
            vec![
                "..",
                "sub",
                "small.txt",
                "mid.txt",
                "big.txt",
                "b.txt",
                "A.txt"
            ]
        );
        // By size ascending; the selection follows its entry.
        let big = p.entries.iter().position(|e| e.name == "big.txt").unwrap();
        p.selected = Some(big);
        p.set_sort(SortField::Size);
        assert_eq!(
            names(&p),
            vec![
                "..",
                "sub",
                "A.txt",
                "b.txt",
                "small.txt",
                "mid.txt",
                "big.txt"
            ]
        );
        assert_eq!(p.entries[p.selected.unwrap()].name, "big.txt");
        // Size again: descending, largest first.
        p.set_sort(SortField::Size);
        assert_eq!(
            names(&p),
            vec![
                "..",
                "sub",
                "big.txt",
                "mid.txt",
                "small.txt",
                "A.txt",
                "b.txt"
            ]
        );
        assert_eq!(p.entries[p.selected.unwrap()].name, "big.txt");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    #[ignore]
    fn picker_listing_perf() {
        for dir in ["/usr/bin", "/usr/lib64"] {
            let t = std::time::Instant::now();
            let p = FilePicker::new(PathBuf::from(dir));
            eprintln!("{}: {} entries in {:?}", dir, p.entries.len(), t.elapsed());
        }
    }

    #[test]
    fn activate_navigates_dirs_and_returns_files() {
        let d = temp_dir("act");
        let mut p = FilePicker::new(d.clone());
        // The "sub" directory (wherever the unsorted order puts it).
        let i = p.entries.iter().position(|e| e.name == "sub").unwrap();
        assert_eq!(p.activate(i), None);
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
    fn normalize_preserves_relative_parent_and_root() {
        assert_eq!(normalize(Path::new("../foo")), PathBuf::from("../foo"));
        assert_eq!(normalize(Path::new("a/../../b")), PathBuf::from("../b"));
        assert_eq!(normalize(Path::new("/../b")), PathBuf::from("/b"));
        assert_eq!(normalize(Path::new("./a//b/../c")), PathBuf::from("a/c"));
    }

    #[test]
    fn new_with_relative_dir_is_absolutized() {
        let p = FilePicker::new(PathBuf::from("."));
        assert!(p.dir.is_absolute(), "dir was {:?}", p.dir);
        assert!(p.error.is_none());
    }

    #[test]
    fn size_sort_survives_navigation() {
        let d = temp_dir("sizenav");
        std::fs::write(d.join("sub/big.txt"), "0123456789").unwrap();
        std::fs::write(d.join("sub/small.txt"), "x").unwrap();
        let mut p = FilePicker::new(d.clone());
        p.set_sort(SortField::Size);
        let sub = p.entries.iter().position(|e| e.name == "sub").unwrap();
        p.activate(sub);
        let files: Vec<(&str, u64)> = p
            .entries
            .iter()
            .filter(|e| !e.is_dir)
            .map(|e| (e.name.as_str(), e.size))
            .collect();
        assert_eq!(files, vec![("small.txt", 1), ("big.txt", 10)]);
        assert_eq!(p.sort_field, Some(SortField::Size));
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
