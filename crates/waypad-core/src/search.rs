//! Document-wide search over the whole text, not just one line:
//! queries may contain newlines (pasted text, multi-line selections),
//! so matches can span line boundaries.
//!
//! Single-line queries - the common case - are matched line by line
//! straight from the buffer, so searching a multi-gigabyte document
//! does not materialize it. Multi-line queries fall back to a
//! whole-text scan.

use crate::buffer::{is_word_char, Pos};
use crate::document::Document;

/// All match starts of `query` in `doc`, in document order.
/// `cap` bounds the work for highlighting callers (0 = unlimited).
pub fn collect(
    doc: &Document,
    query: &str,
    match_case: bool,
    whole_word: bool,
    cap: usize,
) -> Vec<(Pos, Pos)> {
    if query.is_empty() {
        return Vec::new();
    }
    if query.contains('\n') {
        return collect_materialized(doc, query, match_case, whole_word, cap);
    }
    let qlen = query.chars().count();
    let mut out = Vec::new();
    for line in 0..doc.len_lines() {
        let text = doc.buffer.line(line);
        for col in line_hits(&text, query, match_case, whole_word, qlen) {
            out.push((Pos::new(line, col), Pos::new(line, col + qlen)));
            if cap > 0 && out.len() >= cap {
                return out;
            }
        }
    }
    out
}

/// Next occurrence from `from` (wrapping around), or the previous
/// one when `backwards`.
pub fn find(
    doc: &Document,
    query: &str,
    match_case: bool,
    whole_word: bool,
    from: Pos,
    backwards: bool,
) -> Option<(Pos, Pos)> {
    if query.is_empty() {
        return None;
    }
    if query.contains('\n') {
        return find_materialized(doc, query, match_case, whole_word, from, backwards);
    }
    let from = doc.buffer.clamp(from);
    let qlen = query.chars().count();
    let n = doc.len_lines();
    let hit = |line: usize, col: usize| Some((Pos::new(line, col), Pos::new(line, col + qlen)));
    if backwards {
        // Matches ending at or before the caret, on this line or above.
        for line in (0..=from.line).rev() {
            let text = doc.buffer.line(line);
            let hits = line_hits(&text, query, match_case, whole_word, qlen);
            let before = hits
                .into_iter()
                .filter(|c| line != from.line || c + qlen <= from.col)
                .next_back();
            if let Some(c) = before {
                return hit(line, c);
            }
        }
        // Wrap to the last match of the document.
        for line in (0..n).rev() {
            let text = doc.buffer.line(line);
            if let Some(c) = line_hits(&text, query, match_case, whole_word, qlen)
                .into_iter()
                .next_back()
            {
                return hit(line, c);
            }
        }
        None
    } else {
        for line in from.line..n {
            let text = doc.buffer.line(line);
            let hits = line_hits(&text, query, match_case, whole_word, qlen);
            let after = hits
                .into_iter()
                .find(|c| line != from.line || *c >= from.col);
            if let Some(c) = after {
                return hit(line, c);
            }
        }
        // Wrap to the first match of the document.
        for line in 0..=from.line.min(n.saturating_sub(1)) {
            let text = doc.buffer.line(line);
            if let Some(c) = line_hits(&text, query, match_case, whole_word, qlen)
                .into_iter()
                .next()
            {
                return hit(line, c);
            }
        }
        None
    }
}

/// Char columns of every occurrence of a single-line `query` in
/// `line` (whole-word filtered when asked).
fn line_hits(
    line: &str,
    query: &str,
    match_case: bool,
    whole_word: bool,
    qlen: usize,
) -> Vec<usize> {
    let chars: Vec<char> = line.chars().collect();
    if qlen == 0 || qlen > chars.len() {
        return Vec::new();
    }
    let q: Vec<char> = if match_case {
        query.chars().collect()
    } else {
        query.chars().map(lower).collect()
    };
    (0..=chars.len() - qlen)
        .filter(|&i| {
            (0..qlen).all(|k| {
                let c = chars[i + k];
                if match_case {
                    c == q[k]
                } else {
                    lower(c) == q[k]
                }
            }) && (!whole_word
                || (!i
                    .checked_sub(1)
                    .and_then(|p| chars.get(p))
                    .map(|c| is_word_char(*c))
                    .unwrap_or(false)
                    && !chars
                        .get(i + qlen)
                        .map(|c| is_word_char(*c))
                        .unwrap_or(false)))
        })
        .collect()
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

// ---- whole-text fallback (multi-line queries) ----

fn prepare(doc: &Document, query: &str, match_case: bool) -> (Vec<char>, Vec<char>) {
    let chars: Vec<char> = doc.buffer.to_text().chars().collect();
    let q: Vec<char> = if match_case {
        query.chars().collect()
    } else {
        query.chars().map(lower).collect()
    };
    (chars, q)
}

fn matches_at(chars: &[char], q: &[char], i: usize, match_case: bool) -> bool {
    if i + q.len() > chars.len() {
        return false;
    }
    q.iter().enumerate().all(|(k, qc)| {
        let c = chars[i + k];
        if match_case {
            c == *qc
        } else {
            lower(c) == *qc
        }
    })
}

fn word_ok(chars: &[char], i: usize, qlen: usize, whole_word: bool) -> bool {
    if !whole_word {
        return true;
    }
    let before = if i == 0 { None } else { chars.get(i - 1) };
    let after = chars.get(i + qlen);
    !before.map(|c| is_word_char(*c)).unwrap_or(false)
        && !after.map(|c| is_word_char(*c)).unwrap_or(false)
}

fn collect_materialized(
    doc: &Document,
    query: &str,
    match_case: bool,
    whole_word: bool,
    cap: usize,
) -> Vec<(Pos, Pos)> {
    let mut out = Vec::new();
    let (chars, q) = prepare(doc, query, match_case);
    let n = chars.len();
    let qlen = q.len();
    if qlen == 0 || qlen > n {
        return out;
    }
    for i in 0..=n - qlen {
        if matches_at(&chars, &q, i, match_case) && word_ok(&chars, i, qlen, whole_word) {
            out.push((doc.buffer.pos_at(i), doc.buffer.pos_at(i + qlen)));
            if cap > 0 && out.len() >= cap {
                break;
            }
        }
    }
    out
}

fn find_materialized(
    doc: &Document,
    query: &str,
    match_case: bool,
    whole_word: bool,
    from: Pos,
    backwards: bool,
) -> Option<(Pos, Pos)> {
    let (chars, q) = prepare(doc, query, match_case);
    let n = chars.len();
    let qlen = q.len();
    if qlen == 0 || qlen > n {
        return None;
    }
    let from_off = doc.buffer.offset(from).min(n);
    let last_start = n - qlen;
    let hit =
        |i: usize| matches_at(&chars, &q, i, match_case) && word_ok(&chars, i, qlen, whole_word);
    let mut found = None;
    if backwards {
        if let Some(limit) = from_off.checked_sub(qlen) {
            for i in (0..=limit.min(last_start)).rev() {
                if hit(i) {
                    found = Some(i);
                    break;
                }
            }
        }
        if found.is_none() {
            for i in (0..=last_start).rev() {
                if hit(i) {
                    found = Some(i);
                    break;
                }
            }
        }
    } else {
        for i in from_off..=last_start {
            if hit(i) {
                found = Some(i);
                break;
            }
        }
        if found.is_none() {
            for i in 0..from_off.min(last_start + 1) {
                if hit(i) {
                    found = Some(i);
                    break;
                }
            }
        }
    }
    found.map(|i| (doc.buffer.pos_at(i), doc.buffer.pos_at(i + qlen)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Document {
        Document::from_text("t", text, None)
    }

    fn p(line: usize, col: usize) -> Pos {
        Pos::new(line, col)
    }

    #[test]
    fn forward_backward_wrap() {
        let d = doc("one two one two");
        assert_eq!(
            find(&d, "one", true, false, p(0, 0), false),
            Some((p(0, 0), p(0, 3)))
        );
        assert_eq!(
            find(&d, "one", true, false, p(0, 1), false),
            Some((p(0, 8), p(0, 11)))
        );
        assert_eq!(
            find(&d, "one", true, false, p(0, 12), false),
            Some((p(0, 0), p(0, 3)))
        );
        // Inside a match: previous wraps to the last one.
        assert_eq!(
            find(&d, "one", true, false, p(0, 1), true),
            Some((p(0, 8), p(0, 11)))
        );
        assert_eq!(
            find(&d, "one", true, false, p(0, 10), true),
            Some((p(0, 0), p(0, 3)))
        );
        assert_eq!(
            find(&d, "one", true, false, p(0, 12), true),
            Some((p(0, 8), p(0, 11)))
        );
    }

    #[test]
    fn case_insensitive() {
        let d = doc("Hello WORLD");
        assert_eq!(
            find(&d, "world", false, false, p(0, 0), false),
            Some((p(0, 6), p(0, 11)))
        );
        assert_eq!(find(&d, "world", true, false, p(0, 0), false), None);
    }

    #[test]
    fn whole_word() {
        let d = doc("cat catalog cat");
        assert_eq!(
            find(&d, "cat", true, true, p(0, 1), false),
            Some((p(0, 12), p(0, 15)))
        );
        assert_eq!(
            find(&d, "cat", true, false, p(0, 1), false),
            Some((p(0, 4), p(0, 7)))
        );
    }

    #[test]
    fn multiline_query() {
        let d = doc("aaa\nbbb\nccc");
        assert_eq!(
            find(&d, "aa\nbb", true, false, p(0, 0), false),
            Some((p(0, 1), p(1, 2)))
        );
        assert_eq!(
            collect(&d, "aa\nbb", true, false, 0),
            vec![(p(0, 1), p(1, 2))]
        );
        assert_eq!(
            find(&d, "aa\nbb", true, false, p(2, 0), true),
            Some((p(0, 1), p(1, 2)))
        );
    }

    #[test]
    fn multiline_replace_flow() {
        let mut d = doc("x\nstart\nmiddle\nend\ny");
        let (lo, hi) = find(&d, "start\nmiddle", true, false, p(0, 0), false).unwrap();
        assert_eq!((lo, hi), (p(1, 0), p(2, 6)));
        d.replace_range(lo, hi, "done");
        assert_eq!(d.text(), "x\ndone\nend\ny");
    }

    #[test]
    fn unicode_and_edges() {
        let d = doc("héllo wörld");
        assert_eq!(
            find(&d, "wörld", true, false, p(0, 0), false),
            Some((p(0, 6), p(0, 11)))
        );
        assert_eq!(find(&d, "", true, false, p(0, 0), false), None);
        assert_eq!(find(&d, "zzz", true, false, p(0, 0), false), None);
        let d = doc("ab");
        assert_eq!(
            find(&d, "ab", true, false, p(0, 0), false),
            Some((p(0, 0), p(0, 2)))
        );
    }

    #[test]
    fn cap_limits_collection() {
        let d = doc("a a a a a a");
        assert_eq!(collect(&d, "a", true, false, 3).len(), 3);
        assert_eq!(collect(&d, "a", true, false, 0).len(), 6);
    }

    #[test]
    fn streaming_matches_materialized() {
        let docs = [
            "alpha beta gamma\nbeta alpha\n",
            "aaaa\nbbbb\naaaa\n",
            "héllo wörld héllo\n",
            "",
            "one",
        ];
        let queries = ["a", "aa", "alpha", "beta", "é", "ö", "zz", "one", "\\n"];
        let mut seed: u64 = 1234;
        let mut rnd = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % n.max(1)
        };
        for text in docs {
            let d = doc(text);
            for q in queries {
                for case in [true, false] {
                    for whole in [true, false] {
                        assert_eq!(
                            collect(&d, q, case, whole, 0),
                            collect_materialized(&d, q, case, whole, 0),
                            "collect {text:?} {q:?} case={case} whole={whole}"
                        );
                        for _ in 0..8 {
                            let from = d.buffer.pos_at(rnd(d.buffer.char_count() + 1));
                            for backwards in [true, false] {
                                assert_eq!(
                                    find(&d, q, case, whole, from, backwards),
                                    find_materialized(&d, q, case, whole, from, backwards),
                                    "find {text:?} {q:?} from {from:?} back={backwards}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
