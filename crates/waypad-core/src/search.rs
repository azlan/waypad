//! Document-wide search over the whole text, not just one line:
//! queries may contain newlines (pasted text, multi-line selections),
//! so matches can span line boundaries.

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
    let mut out = Vec::new();
    let Some((chars, q)) = prepare(doc, query, match_case) else {
        return out;
    };
    let n = chars.len();
    let qlen = q.len();
    if qlen > n {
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

/// Next occurrence from `from` (wrapping around), or the previous
/// one when `backwards`. Returns the match range as buffer positions.
pub fn find(
    doc: &Document,
    query: &str,
    match_case: bool,
    whole_word: bool,
    from: Pos,
    backwards: bool,
) -> Option<(Pos, Pos)> {
    let (chars, q) = prepare(doc, query, match_case)?;
    let n = chars.len();
    let qlen = q.len();
    if qlen > n {
        return None;
    }
    let from_off = doc.buffer.offset(from).min(n);
    let last_start = n - qlen;
    let hit =
        |i: usize| matches_at(&chars, &q, i, match_case) && word_ok(&chars, i, qlen, whole_word);
    let mut found = None;
    if backwards {
        // Only matches ending at or before `from`: Find Previous from
        // inside a match skips it instead of re-finding it.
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

/// Query and document as char vectors, query lowercased when the
/// search is case-insensitive. `None` for an empty query.
fn prepare(doc: &Document, query: &str, match_case: bool) -> Option<(Vec<char>, Vec<char>)> {
    if query.is_empty() {
        return None;
    }
    let chars: Vec<char> = doc.buffer.to_text().chars().collect();
    let q: Vec<char> = if match_case {
        query.chars().collect()
    } else {
        query.chars().map(lower).collect()
    };
    Some((chars, q))
}

fn lower(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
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
        // Wrap to the first match.
        assert_eq!(
            find(&d, "one", true, false, p(0, 12), false),
            Some((p(0, 0), p(0, 3)))
        );
        // Backwards wraps to the last match.
        // Inside a match: previous wraps to the last one.
        assert_eq!(
            find(&d, "one", true, false, p(0, 1), true),
            Some((p(0, 8), p(0, 11)))
        );
        // Inside the second match: previous is the first.
        assert_eq!(
            find(&d, "one", true, false, p(0, 10), true),
            Some((p(0, 0), p(0, 3)))
        );
        // After the second match: previous is the second.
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
        // "aa\nbb" spans the first two lines.
        assert_eq!(
            find(&d, "aa\nbb", true, false, p(0, 0), false),
            Some((p(0, 1), p(1, 2)))
        );
        // Highlight collection sees it too.
        let all = collect(&d, "aa\nbb", true, false, 0);
        assert_eq!(all, vec![(p(0, 1), p(1, 2))]);
        // Backwards finds the same one.
        assert_eq!(
            find(&d, "aa\nbb", true, false, p(2, 0), true),
            Some((p(0, 1), p(1, 2)))
        );
    }

    #[test]
    fn multiline_replace_flow() {
        // Mirrors what the replace bar does: select a match, replace it.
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
}
