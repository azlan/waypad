//! Seeded fuzzing of file open/save round-trips across encodings,
//! BOMs, mixed line endings and the bounded-prefix mapped open path.

use waypad_core::{Document, Encoding, LineEnding, Pos};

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

#[test]
fn fuzz_open_mapped_matches_open_and_saves_same_bytes() {
    let dir = std::env::temp_dir().join(format!("waypad-fuzz-fmt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.bin");
    let mut r = Rng(0xfeed_beef_1234_5678);
    let encs = [
        Encoding::Utf8,
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::Latin1,
    ];
    let texts = [
        "hello\nworld\n",
        "héllo\nwörld\n",
        "a\r\nb\r\nc\r\n",
        "one\rtwo\rthree\r",
        "a\r\nb\nc\rd",
        "",
        "\n",
        "日本語\n😀 emoji\n",
        "é",
    ];
    for case in 0..200 {
        let enc = encs[r.n(encs.len())];
        let mut text = String::new();
        while text.len() < r.n(80) + 1 {
            let t = texts[r.n(texts.len())];
            if enc == Encoding::Latin1 && t.chars().any(|c| c as u32 > 255) {
                text.push_str("café\n");
            } else {
                text.push_str(t);
            }
        }
        if enc == Encoding::Latin1 {
            text = text.chars().filter(|c| (*c as u32) <= 255).collect();
        }
        let bom = r.b();
        let le = [LineEnding::Lf, LineEnding::Crlf, LineEnding::Cr][r.n(3)];
        if r.b() {
            // Ensure at least one occurrence of this ending so the
            // detection has something to find.
            let eol = match le {
                LineEnding::Lf => "\n",
                LineEnding::Crlf => "\r\n",
                LineEnding::Cr => "\r",
            };
            text.push_str(eol);
        }
        let bytes = enc.encode(&text, bom);
        std::fs::write(&src, &bytes).unwrap();
        let normal = Document::open("a", &src).unwrap();
        let mapped = Document::open_mapped("b", &src).unwrap();
        assert_eq!(
            mapped.text(),
            normal.text(),
            "case {case} enc {enc:?} bom {bom} le {le:?}"
        );
        assert_eq!(mapped.encoding, normal.encoding, "case {case} enc");
        assert_eq!(mapped.bom, normal.bom, "case {case} bom");
        assert_eq!(mapped.line_ending, normal.line_ending, "case {case} le");
        assert_eq!(
            mapped.mixed_endings.is_some(),
            normal.mixed_endings.is_some(),
            "case {case} mixed"
        );
        // Save both after same edit and compare bytes.
        let mut a = normal;
        let mut b = mapped;
        let line = r.n(a.buffer.line_count());
        let col = r.n(a.buffer.line_len(line) + 1);
        a.set_caret(Pos::new(line, col), false);
        b.set_caret(Pos::new(line, col), false);
        let ins = ["x", "\n", "é", "\r\n", "日"][r.n(5)];
        let ins = if enc == Encoding::Latin1 && (ins == "é" || ins == "日") {
            "x"
        } else {
            ins
        };
        a.insert(ins);
        b.insert(ins);
        let outa = dir.join("a.out");
        let outb = dir.join("b.out");
        a.save_to(&outa).unwrap();
        b.save_to(&outb).unwrap();
        let ba = std::fs::read(&outa).unwrap();
        let bb = std::fs::read(&outb).unwrap();
        assert_eq!(
            ba, bb,
            "case {case} saved bytes differ enc {enc:?} bom {bom} le {le:?} text {text:?}"
        );
        assert_eq!(b.text(), a.text(), "case {case} edited text");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fuzz_open_mapped_mixed_endings_and_prefix_cut() {
    let dir = std::env::temp_dir().join(format!("waypad-fuzz-mix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.bin");
    // Mixed endings across all encodings.
    let mixed = [
        ("a\nb\r\nc\rd\n", Encoding::Utf8, false),
        ("a\r\nb\nc\r\nd", Encoding::Utf8, true),
        ("one\ntwo\r\nthree\r", Encoding::Utf16Le, true),
        ("x\ry\r\nz\n", Encoding::Utf16Be, true),
        ("café\r\nligne\ndeux\r", Encoding::Latin1, false),
    ];
    for (text, enc, bom) in mixed {
        let bytes = enc.encode(text, bom);
        std::fs::write(&src, &bytes).unwrap();
        let a = Document::open("a", &src).unwrap();
        let b = Document::open_mapped("b", &src).unwrap();
        assert_eq!(b.text(), a.text(), "{enc:?} {text:?}");
        assert_eq!(b.line_ending, a.line_ending, "{enc:?} {text:?}");
        assert_eq!(b.encoding, a.encoding, "{enc:?} {text:?}");
        assert_eq!(b.mixed_endings.is_some(), a.mixed_endings.is_some());
    }
    // UTF-8 multibyte char straddling the 64 KiB prefix boundary.
    let mut s = "a".repeat(65_535);
    s.push('é');
    s.push('\n');
    std::fs::write(&src, &s).unwrap();
    let a = Document::open("a", &src).unwrap();
    let b = Document::open_mapped("b", &src).unwrap();
    assert_eq!(b.encoding, Encoding::Utf8);
    assert_eq!(b.text(), a.text());
    // Latin-1 file whose last byte looks like an incomplete UTF-8
    // lead: must stay Latin-1 (not raw UTF-8).
    std::fs::write(&src, b"hello caf\xE9").unwrap();
    let a = Document::open("a", &src).unwrap();
    let b = Document::open_mapped("b", &src).unwrap();
    assert_eq!(a.encoding, Encoding::Latin1);
    assert_eq!(b.encoding, Encoding::Latin1);
    assert_eq!(b.text(), a.text());
    assert_eq!(b.text(), "hello café");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mapped_open_validates_whole_file_not_just_prefix() {
    let dir = std::env::temp_dir().join(format!("waypad-fuzz-whole-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.bin");
    let out = dir.join("out.bin");

    // Invalid UTF-8 and CRs after the 64 KiB prefix must select the
    // transcoding path, matching Document::open.
    let cases: Vec<Vec<u8>> = vec![
        {
            let mut v = vec![b'a'; 70_000];
            v.extend_from_slice(b"\n\xC0\xAFxyzwqrs\nSECOND LINE\n");
            v
        },
        {
            let mut v = vec![b'a'; 70_000];
            v.extend_from_slice(b"\r\nb\r\nc\r\n");
            v
        },
    ];
    for bytes in cases {
        std::fs::write(&src, &bytes).unwrap();
        let mut a = Document::open("a", &src).unwrap();
        let mut b = Document::open_mapped("b", &src).unwrap();
        assert_eq!(b.encoding, a.encoding);
        assert_eq!(b.line_ending, a.line_ending);
        assert_eq!(b.text(), a.text());
        b.set_caret(waypad_core::Pos::new(1, 0), false);
        a.set_caret(waypad_core::Pos::new(1, 0), false);
        b.insert("MARK");
        a.insert("MARK");
        assert_eq!(b.text(), a.text());
        b.save_to(&out).unwrap();
        a.save_to(&out).unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn latin1_conversion_refuses_unrepresentable_chars() {
    let mut d = Document::from_text("d", "café → 😀", None);
    assert!(!d.set_encoding(Encoding::Latin1));
    assert_eq!(d.encoding, Encoding::Utf8);
    assert!(!d.dirty);
    let mut e = Document::from_text("e", "café", None);
    assert!(e.set_encoding(Encoding::Latin1));
    assert_eq!(e.encoding, Encoding::Latin1);
    assert!(e.dirty);
}

#[test]
fn inserted_and_pasted_crlf_is_normalized() {
    let dir = std::env::temp_dir().join(format!("waypad-fuzz-insert-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.txt");
    std::fs::write(&src, b"a\r\nb\r\n").unwrap();
    let mut d = Document::open("d", &src).unwrap();
    d.set_caret(waypad_core::Pos::new(0, 1), false);
    d.insert("X\r\nY");
    assert_eq!(d.text(), "aX\nY\nb\n");
    assert_eq!(d.len_lines(), 4);
    d.save().unwrap();
    assert_eq!(std::fs::read(&src).unwrap(), b"aX\r\nY\r\nb\r\n");

    let mut e = Document::open("e", &src).unwrap();
    e.set_caret(waypad_core::Pos::new(0, 0), false);
    e.paste_multi("one\r\ntwo\r\n");
    assert_eq!(e.text(), "one\ntwo\naX\nY\nb\n");
    let _ = std::fs::remove_dir_all(&dir);
}
