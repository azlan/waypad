//! Deterministic randomized operations against the editing model.
//!
//! These are seeded, reproducible fuzz regressions: every operation is
//! checked for caret/selection validity, and undo/redo must converge back
//! to the exact original text.

use waypad_core::{CaseMode, Document, Movement, Pos};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn n(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() >> 33) as usize % n
        }
    }

    fn b(&mut self) -> bool {
        self.next() & 1 != 0
    }
}

const TEXTS: [&str; 14] = [
    "x",
    "hello",
    "é",
    "\n",
    "a b",
    "X\nY",
    "  \t",
    "日本語",
    "foo\n\nbar",
    " ",
    "\t",
    "don't",
    "()",
    "line\n",
];

fn rand_text(r: &mut Rng) -> &'static str {
    TEXTS[r.n(TEXTS.len())]
}

fn random_pos(r: &mut Rng, d: &Document) -> Pos {
    let line = r.n(d.buffer.line_count());
    let col = r.n(d.buffer.line_len(line) + 1);
    Pos::new(line, col)
}

fn check_cursors(doc: &Document, label: &str) {
    let end = doc.buffer.doc_end();
    for c in doc.all_cursors() {
        assert!(
            c.caret <= end,
            "{label}: caret {:?} > end {end:?}",
            c.caret
        );
        assert_eq!(
            doc.buffer.clamp(c.caret),
            c.caret,
            "{label}: caret unclamped {:?}",
            c.caret
        );
        if let Some(a) = c.anchor {
            assert!(a <= end, "{label}: anchor {a:?} > end {end:?}");
            assert_eq!(
                doc.buffer.clamp(a),
                a,
                "{label}: anchor unclamped {a:?}"
            );
        }
    }
}

#[test]
fn random_document_editing_ops_keep_cursors_valid_and_undoable() {
    let base = "  alpha beta\nsecond  line\n\n  third line\nlast";
    let mut r = Rng(4242);
    for seed in 0..40 {
        let mut d = Document::from_text("t", base, None);
        let mut hist = String::new();
        for it in 0..200 {
            let op = r.n(31);
            hist.push_str(&format!(" {op}"));
            match op {
                0 => d.insert(rand_text(&mut r)),
                1 => {
                    d.backspace();
                }
                2 => {
                    d.delete_forward();
                }
                3 => {
                    d.delete_word_back();
                }
                4 => {
                    d.delete_word_forward();
                }
                5 => {
                    d.delete_selection();
                }
                6 => d.duplicate_line(),
                7 => d.delete_lines(),
                8 => d.move_line(r.b()),
                9 => d.delete_to_line_end(),
                10 => d.delete_to_line_start(),
                11 => d.toggle_comment("// "),
                12 => d.indent_lines(4),
                13 => d.unindent_lines(4),
                14 => d.join_lines(),
                15 => d.remove_empty_lines(),
                16 => d.remove_duplicate_lines(),
                17 => d.convert_indentation(4, r.b()),
                18 => d.sort_lines(r.b()),
                19 => d.trim_trailing_whitespace(),
                20 => {
                    let mode = [CaseMode::Upper, CaseMode::Lower, CaseMode::Swap][r.n(3)];
                    d.transform_case(mode);
                }
                21 => d.select_all(),
                22 => d.newline(),
                23 => {
                    let p = random_pos(&mut r, &d);
                    d.select_word_at(p);
                }
                24 => {
                    let p = random_pos(&mut r, &d);
                    d.select_line_at(p);
                }
                25 => {
                    let p = random_pos(&mut r, &d);
                    let q = random_pos(&mut r, &d);
                    let t = rand_text(&mut r);
                    d.replace_range(p, q, t);
                }
                26 => {
                    d.add_next_occurrence();
                }
                27 => {
                    d.skip_next_occurrence();
                }
                28 => {
                    let t = rand_text(&mut r);
                    d.paste_multi(t);
                }
                29 => d.split_selection_into_lines(),
                30 => d.collapse_cursors(),
                _ => {}
            }
            check_cursors(&d, &format!("seed {seed} it {it} hist {hist}"));
        }
        let final_text = d.text();
        let mut guard = 0;
        while d.undo() {
            guard += 1;
            assert!(guard < 5000, "seed {seed}: undo does not converge");
            check_cursors(&d, &format!("seed {seed} undo {guard}"));
        }
        assert_eq!(d.text(), base, "seed {seed}: undo all restores base");
        while d.redo() {
            guard += 1;
            assert!(guard < 5000, "seed {seed}: redo does not converge");
            check_cursors(&d, &format!("seed {seed} redo {guard}"));
        }
        assert_eq!(d.text(), final_text, "seed {seed}: redo all restores final");
    }
}

#[test]
fn random_multi_cursor_ops_keep_invariants() {
    for seed in 1..=80u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut d = Document::from_text("t", &rand_text(&mut r).repeat(r.n(4) + 1), None);
        let initial = d.text();
        let mut hist = String::new();
        for it in 0..150 {
            let op = r.n(24);
            hist.push_str(&format!(" {op}"));
            match op {
                0..=3 => {
                    let pos = random_pos(&mut r, &d);
                    d.set_caret(pos, r.b());
                    if !r.b() {
                        d.clear_selection();
                    }
                }
                4..=6 => {
                    let m = [
                        Movement::Left,
                        Movement::Right,
                        Movement::Up,
                        Movement::Down,
                        Movement::WordLeft,
                        Movement::WordRight,
                        Movement::Home,
                        Movement::End,
                        Movement::DocStart,
                        Movement::DocEnd,
                        Movement::PageUp,
                        Movement::PageDown,
                    ][r.n(12)];
                    d.move_caret(m, r.b(), r.n(30) + 1);
                }
                7..=8 => {
                    let s = rand_text(&mut r);
                    d.insert(s);
                }
                9 => {
                    d.backspace();
                }
                10 => {
                    d.delete_forward();
                }
                11 => {
                    d.delete_word_back();
                }
                12 => {
                    d.delete_word_forward();
                }
                13 => {
                    d.delete_selection();
                }
                14 => {
                    let pos = random_pos(&mut r, &d);
                    if r.b() {
                        d.add_cursor(pos, None);
                    } else {
                        let pos2 = random_pos(&mut r, &d);
                        d.add_cursor(pos, Some(pos2));
                    }
                }
                15 => {
                    let a = random_pos(&mut r, &d);
                    let b = random_pos(&mut r, &d);
                    d.set_column_selection(a, b);
                }
                16 => d.newline(),
                17 => d.duplicate_line(),
                18 => d.delete_lines(),
                19 => d.move_line(r.b()),
                20 => {
                    d.add_next_occurrence();
                }
                21 => {
                    d.paste_multi(rand_text(&mut r));
                }
                22 => d.split_selection_into_lines(),
                23 => d.collapse_cursors(),
                _ => {}
            }
            check_cursors(&d, &format!("seed {seed} it {it} hist {hist}"));
        }
        let mut guard = 0;
        while d.undo() {
            guard += 1;
            assert!(guard < 5000, "seed {seed}: undo does not converge");
            check_cursors(&d, &format!("seed {seed} undo {guard}"));
        }
        assert_eq!(d.text(), initial, "seed {seed}: undo all restores initial");
    }
}
