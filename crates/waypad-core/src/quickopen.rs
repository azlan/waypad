//! File collection and fuzzy filtering behind Ctrl+P (Goto File).
//!
//! Synchronous and bounded: opening the palette walks the workspace
//! root (plus open/recent files) up to fixed file/directory limits,
//! skipping hidden entries and symlinks so it cannot wander out of
//! the project.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

const MAX_DEPTH: usize = 12;
const MAX_DIRS: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickFile {
    pub path: PathBuf,
    pub name: String,
    /// Path relative to the workspace root when inside it, otherwise
    /// the absolute path.
    pub display: String,
}

/// Collect candidate files: existing `extra` paths first (open tabs,
/// recent files), then a bounded recursive walk of `root`.
pub fn collect_files(root: &Path, extra: &[PathBuf], max_files: usize) -> Vec<QuickFile> {
    if max_files == 0 {
        return Vec::new();
    }
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for p in extra {
        if out.len() >= max_files {
            break;
        }
        let Ok(canon) = std::fs::canonicalize(p) else {
            continue;
        };
        if !canon.is_file() || !seen.insert(canon.clone()) {
            continue;
        }
        if let Some(qf) = make_file(&root, &canon) {
            out.push(qf);
        }
    }
    if !root.is_dir() || out.len() >= max_files {
        return out;
    }
    let mut scanned = Vec::new();
    let mut stack = vec![(root.clone(), 0usize)];
    let mut dirs = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if dirs >= MAX_DIRS || out.len() + scanned.len() >= max_files {
            break;
        }
        dirs += 1;
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for entry in entries {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if ft.is_dir() {
                if depth < MAX_DEPTH {
                    subdirs.push((path, depth + 1));
                }
            } else if ft.is_file() {
                if let Ok(canon) = std::fs::canonicalize(&path) {
                    if seen.insert(canon.clone()) {
                        if let Some(qf) = make_file(&root, &canon) {
                            scanned.push(qf);
                        }
                    }
                }
                if out.len() + scanned.len() >= max_files {
                    break;
                }
            }
        }
        for d in subdirs.into_iter().rev() {
            stack.push(d);
        }
    }
    scanned.sort_by(|a, b| a.display.cmp(&b.display));
    let room = max_files.saturating_sub(out.len());
    out.extend(scanned.into_iter().take(room));
    out
}

fn make_file(root: &Path, path: &Path) -> Option<QuickFile> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    let display = path
        .strip_prefix(root)
        .ok()
        .filter(|r| !r.as_os_str().is_empty())
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    Some(QuickFile {
        path: path.to_path_buf(),
        name,
        display,
    })
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Best score over every possible subsequence alignment of `query`
/// in `text`: the exhaustive fuzzy-match scoring from Forrest Smith's
/// lib_fts / Sublime-style Goto Anything (v0.2 weights), computed by
/// dynamic programming instead of bounded recursion. Separators are
/// extended with path punctuation (`/`, `\\`, `-`, `.`) since waypad
/// matches relative file paths.
fn fuzzy_score(query: &[char], text: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    // Cheap subsequence rejection before the scoring DP.
    let mut qi = 0usize;
    for ch in text.chars() {
        if qi < query.len() && lower(ch) == query[qi] {
            qi += 1;
            if qi == query.len() {
                break;
            }
        }
    }
    if qi != query.len() {
        return None;
    }
    const SEQUENTIAL_BONUS: i64 = 15;
    const SEPARATOR_BONUS: i64 = 30;
    const CAMEL_BONUS: i64 = 30;
    const FIRST_LETTER_BONUS: i64 = 15;
    const LEADING_LETTER_PENALTY: i64 = -5;
    const MAX_LEADING_LETTER_PENALTY: i64 = -15;
    const UNMATCHED_LETTER_PENALTY: i64 = -1;
    const MIN: i64 = i64::MIN / 4;

    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let m = query.len();
    if m > n {
        return None;
    }
    let is_separator = |c: char| matches!(c, '_' | ' ' | '/' | '\\' | '-' | '.');
    // Position-local bonuses are independent of which alignment picks
    // the character.
    let mut pos_bonus = vec![0i64; n];
    for j in 0..n {
        if j == 0 {
            pos_bonus[j] += FIRST_LETTER_BONUS;
        } else {
            let prev = chars[j - 1];
            if is_separator(prev) {
                pos_bonus[j] += SEPARATOR_BONUS;
            }
            if prev.is_lowercase() && chars[j].is_uppercase() {
                pos_bonus[j] += CAMEL_BONUS;
            }
        }
    }
    let mut dp_prev = vec![MIN; n];
    for j in 0..n {
        if lower(chars[j]) == query[0] {
            let penalty = (LEADING_LETTER_PENALTY * j as i64).max(MAX_LEADING_LETTER_PENALTY);
            dp_prev[j] = pos_bonus[j] + penalty;
        }
    }
    for &pc in &query[1..] {
        let mut dp_cur = vec![MIN; n];
        let mut best_before = MIN;
        for j in 0..n {
            let mut best_prev = best_before;
            if j > 0 && dp_prev[j - 1] != MIN {
                best_prev = best_prev.max(dp_prev[j - 1] + SEQUENTIAL_BONUS);
            }
            if best_prev != MIN && lower(chars[j]) == pc {
                dp_cur[j] = best_prev + pos_bonus[j];
            }
            if dp_prev[j] != MIN {
                best_before = best_before.max(dp_prev[j]);
            }
        }
        dp_prev = dp_cur;
    }
    let best = dp_prev.into_iter().max().unwrap_or(MIN);
    if best == MIN {
        return None;
    }
    let unmatched = (n - m) as i64 * UNMATCHED_LETTER_PENALTY;
    Some(100 + unmatched + best)
}

/// Indices of `files` matching `query`, best first (capped at
/// `limit`; 0 = unlimited). An empty query keeps collection order,
/// where open/recent files come first.
pub fn filter_indices(files: &[QuickFile], query: &str, limit: usize) -> Vec<usize> {
    let query: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(lower)
        .collect();
    if query.is_empty() {
        let n = if limit == 0 {
            files.len()
        } else {
            files.len().min(limit)
        };
        return (0..n).collect();
    }
    let mut scored: Vec<(i64, usize)> = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let name = fuzzy_score(&query, &f.name).map(|s| s + 100);
        let display = fuzzy_score(&query, &f.display);
        let score = match (name, display) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(s) = score {
            scored.push((s, i));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    if limit > 0 {
        scored.truncate(limit);
    }
    scored.into_iter().map(|(_, i)| i).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "waypad-quick-{tag}-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn collects_extra_first_then_bounded_project_files() {
        let dir = temp_dir("collect");
        std::fs::create_dir_all(dir.join("src/inner")).unwrap();
        std::fs::create_dir_all(dir.join(".hidden")).unwrap();
        std::fs::write(dir.join("z.txt"), "z").unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(dir.join("src/inner/deep.rs"), "").unwrap();
        std::fs::write(dir.join(".hidden/secret.txt"), "").unwrap();
        let outside = temp_dir("outside").join("other.txt");
        std::fs::write(&outside, "o").unwrap();
        let files = collect_files(&dir, &[outside.clone(), dir.join("z.txt")], 100);
        assert_eq!(files[0].path, outside.canonicalize().unwrap());
        assert_eq!(files[1].path, dir.join("z.txt").canonicalize().unwrap());
        assert!(files.iter().any(|f| f.display == "src/main.rs"));
        assert!(files.iter().any(|f| f.display == "src/inner/deep.rs"));
        assert!(files.iter().all(|f| !f.display.contains(".hidden")));
        // Cap is respected including extras.
        let capped = collect_files(&dir, &[outside], 3);
        assert_eq!(capped.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fuzzy_filter_prefers_filenames_and_path_starts() {
        let files = vec![
            QuickFile {
                path: PathBuf::from("/p/docs/main_guide.md"),
                name: "main_guide.md".into(),
                display: "docs/main_guide.md".into(),
            },
            QuickFile {
                path: PathBuf::from("/p/src/main.rs"),
                name: "main.rs".into(),
                display: "src/main.rs".into(),
            },
            QuickFile {
                path: PathBuf::from("/p/src/lib.rs"),
                name: "lib.rs".into(),
                display: "src/lib.rs".into(),
            },
        ];
        let hits = filter_indices(&files, "main", 10);
        assert_eq!(hits, vec![1, 0], "shorter main.rs first, path mismatch out");
        assert!(filter_indices(&files, "zzz", 10).is_empty());
        // Subsequence matches the relative path too.
        let hits = filter_indices(&files, "src/lib", 10);
        assert_eq!(hits, vec![2]);
        // Empty query preserves collection order and respects limit.
        assert_eq!(filter_indices(&files, " ", 2), vec![0, 1]);
        assert_eq!(filter_indices(&files, "", 0), vec![0, 1, 2]);
    }

    #[test]
    fn exhaustive_scoring_rewards_camel_case_separators_and_start() {
        let pat = |q: &str| q.chars().map(lower).collect::<Vec<char>>();
        let camel = fuzzy_score(&pat("lll"), "SVisualLoggerLogsList.h").unwrap();
        let flat = fuzzy_score(&pat("lll"), "svisualloggerlogslist.h").unwrap();
        assert!(camel > flat, "camel-case LLL alignment wins: {camel} vs {flat}");
        let sep = fuzzy_score(&pat("fb"), "foo_bar").unwrap();
        let plain = fuzzy_score(&pat("fb"), "foobar").unwrap();
        assert!(sep > plain, "separator bonus: {sep} vs {plain}");
        let start = fuzzy_score(&pat("foo"), "foo_extra_long").unwrap();
        let late = fuzzy_score(&pat("foo"), "late_foo").unwrap();
        // The leading penalty caps at -15 and unmatched chars still count;
        // a start match should beat the same pattern late in a similar string.
        let start2 = fuzzy_score(&pat("foo"), "fooxxxxxxxx").unwrap();
        let late2 = fuzzy_score(&pat("foo"), "xxxxfooxxxx").unwrap();
        assert!(start2 > late2, "start bonus/leading penalty: {start2} vs {late2}");
        let _ = (start, late);
        assert!(fuzzy_score(&pat("xyz"), "foo_bar").is_none());
        assert_eq!(fuzzy_score(&pat(""), "anything"), Some(0));
    }
}
