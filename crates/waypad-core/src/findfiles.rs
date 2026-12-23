//! Recursive text search across a directory tree (Find in Files).

use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub path: PathBuf,
    /// 0-based line.
    pub line: usize,
    /// 0-based char column.
    pub col: usize,
    /// Line text (trailing whitespace trimmed).
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct SearchOptions {
    pub match_case: bool,
    pub max_hits: usize,
    pub max_file_bytes: u64,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            match_case: false,
            max_hits: 500,
            max_file_bytes: 8 * 1024 * 1024,
        }
    }
}

/// Search `dir` recursively for `query`. Hidden entries, symlinks,
/// binaries (NUL bytes), non-UTF-8 files and files over
/// `max_file_bytes` are skipped. Results stop at `max_hits`.
pub fn find_in_files(dir: &Path, query: &str, opts: &SearchOptions) -> Vec<Hit> {
    let mut out = Vec::new();
    if query.is_empty() {
        return out;
    }
    walk(dir, query, opts, &mut out, 0);
    out
}

fn walk(dir: &Path, query: &str, opts: &SearchOptions, out: &mut Vec<Hit>, depth: usize) {
    if depth > 32 || out.len() >= opts.max_hits {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if out.len() >= opts.max_hits {
            return;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_dir() {
            walk(&path, query, opts, out, depth + 1);
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        if std::fs::metadata(&path)
            .map(|m| m.len() > opts.max_file_bytes)
            .unwrap_or(true)
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        'lines: for (line_no, line) in text.lines().enumerate() {
            for col in match_cols(line, query, opts.match_case) {
                out.push(Hit {
                    path: path.clone(),
                    line: line_no,
                    col,
                    text: line.trim_end().to_string(),
                });
                if out.len() >= opts.max_hits {
                    return;
                }
                if out.len() >= opts.max_hits {
                    break 'lines;
                }
            }
        }
    }
}

/// Char columns of every non-overlapping-free (overlapping allowed)
/// occurrence of `query` in `line`.
pub fn match_cols(line: &str, query: &str, match_case: bool) -> Vec<usize> {
    let chars: Vec<char> = line.chars().collect();
    let q: Vec<char> = if match_case {
        query.chars().collect()
    } else {
        query.chars().map(lower).collect()
    };
    if q.is_empty() || q.len() > chars.len() {
        return Vec::new();
    }
    (0..=chars.len() - q.len())
        .filter(|&i| {
            (0..q.len()).all(|k| {
                let c = chars[i + k];
                if match_case {
                    c == q[k]
                } else {
                    lower(c) == q[k]
                }
            })
        })
        .collect()
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_tree(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("waypad-fif-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join(".hidden")).unwrap();
        std::fs::write(dir.join("a.txt"), "alpha waypad\nbeta\nwaypad again\n").unwrap();
        std::fs::write(dir.join("sub/b.rs"), "let waypad = 1;\nWAYPAD\n").unwrap();
        std::fs::write(dir.join(".hidden/c.txt"), "waypad\n").unwrap();
        std::fs::write(dir.join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
        dir
    }

    #[test]
    fn finds_recursively_and_skips_hidden_and_binary() {
        let dir = temp_tree("basic");
        let hits = find_in_files(&dir, "waypad", &SearchOptions::default());
        // 2 in a.txt + 2 in sub/b.rs (case-insensitive), none
        // hidden/binary.
        assert_eq!(hits.len(), 4, "{hits:?}");
        assert!(hits
            .iter()
            .any(|h| h.path.ends_with("sub/b.rs") && h.line == 0 && h.col == 4));
        assert!(hits
            .iter()
            .all(|h| !h.path.to_string_lossy().contains(".hidden")));
        assert!(hits.iter().all(|h| !h.path.ends_with("bin.dat")));
        // Case-sensitive finds fewer.
        let opts = SearchOptions {
            match_case: true,
            ..Default::default()
        };
        let hits = find_in_files(&dir, "waypad", &opts);
        // "WAYPAD" no longer matches.
        assert_eq!(hits.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn respects_limits_and_empty_query() {
        let dir = temp_tree("limits");
        assert!(find_in_files(&dir, "", &SearchOptions::default()).is_empty());
        let opts = SearchOptions {
            max_hits: 1,
            ..Default::default()
        };
        assert_eq!(find_in_files(&dir, "waypad", &opts).len(), 1);
        let opts = SearchOptions {
            max_file_bytes: 3,
            ..Default::default()
        };
        assert!(find_in_files(&dir, "waypad", &opts).is_empty());
        assert!(find_in_files(&dir.join("missing"), "x", &SearchOptions::default()).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn columns_are_char_based() {
        let cols = match_cols("héllo héllo", "héllo", true);
        assert_eq!(cols, vec![0, 6]);
        assert_eq!(match_cols("abc", "b", true), vec![1]);
        assert_eq!(match_cols("aaa", "aa", true), vec![0, 1]);
        assert!(match_cols("abc", "abcd", true).is_empty());
    }
}
