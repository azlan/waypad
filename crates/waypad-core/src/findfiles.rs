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
    pub whole_word: bool,
    pub max_hits: usize,
    pub max_file_bytes: u64,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            match_case: false,
            whole_word: false,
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
        'lines: for (line_no, line) in split_lines(text).into_iter().enumerate() {
            for col in match_cols_opts(line, query, opts.match_case, opts.whole_word) {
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

/// Split a text into lines accepting LF, CRLF and lone CR endings
/// (matching waypad's line-ending normalization; trailing newline
/// does not add an empty line, like `str::lines`).
fn split_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                out.push(&text[start..i]);
                i += if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    2
                } else {
                    1
                };
                start = i;
            }
            b'\n' => {
                out.push(&text[start..i]);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        out.push(&text[start..]);
    }
    out
}

/// Char columns of every occurrence of `query` in `line`.
pub fn match_cols(line: &str, query: &str, match_case: bool) -> Vec<usize> {
    match_cols_opts(line, query, match_case, false)
}

/// Char columns of every occurrence of `query` in `line`, optionally
/// requiring whole-word boundaries.
pub fn match_cols_opts(
    line: &str,
    query: &str,
    match_case: bool,
    whole_word: bool,
) -> Vec<usize> {
    let chars: Vec<char> = line.chars().collect();
    let q: Vec<char> = if match_case {
        query.chars().collect()
    } else {
        query.chars().map(lower).collect()
    };
    if q.is_empty() || q.len() > chars.len() {
        return Vec::new();
    }
    let word = crate::buffer::is_word_char;
    (0..=chars.len() - q.len())
        .filter(|&i| {
            (0..q.len()).all(|k| {
                let c = chars[i + k];
                if match_case {
                    c == q[k]
                } else {
                    lower(c) == q[k]
                }
            }) && (!whole_word
                || (!i.checked_sub(1).map(|p| word(chars[p])).unwrap_or(false)
                    && !chars.get(i + q.len()).copied().map(word).unwrap_or(false)))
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

    #[test]
    fn whole_word_and_cr_only_lines() {
        let dir = temp_tree("crword");
        std::fs::write(dir.join("cr.txt"), "one\rtwo\rtarget\r").unwrap();
        let hits = find_in_files(&dir, "target", &SearchOptions::default());
        let hit = hits.iter().find(|h| h.path.ends_with("cr.txt")).unwrap();
        assert_eq!(hit.line, 2);
        assert_eq!(hit.col, 0);
        assert_eq!(hit.text, "target");
        std::fs::write(dir.join("words.txt"), "cat catalog cat\n").unwrap();
        let opts = SearchOptions {
            whole_word: true,
            ..Default::default()
        };
        let hits = find_in_files(&dir, "cat", &opts);
        let cats: Vec<_> = hits
            .iter()
            .filter(|h| h.path.ends_with("words.txt"))
            .collect();
        assert_eq!(cats.len(), 2);
        assert_eq!(cats[0].col, 0);
        assert_eq!(cats[1].col, 12);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
