//! Seeded fuzzing for the transcoding source (mapped files in every
//! supported encoding + checkpoint boundaries) and journal replay
//! corruption (never panic on truncated/bit-flipped/random input).

use waypad_core::{ByteSource, MappedFile, TranscodeKind, TranscodedSource};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0
    }
    fn n(&mut self, n: usize) -> usize { if n == 0 { 0 } else { (self.next() >> 33) as usize % n } }
    fn b(&mut self) -> bool { self.next() & 1 != 0 }
}

fn normalize_lf(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') { chars.next(); }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

fn expected(bytes: &[u8], kind: TranscodeKind, bom: bool) -> Vec<u8> {
    let body = if bom {
        match kind {
            TranscodeKind::Utf8 => bytes.strip_prefix(&[0xEF,0xBB,0xBF][..]).unwrap_or(bytes),
            _ => bytes.strip_prefix(&[0xFF,0xFE][..]).or_else(|| bytes.strip_prefix(&[0xFE,0xFF][..])).unwrap_or(bytes),
        }
    } else { bytes };
    if kind == TranscodeKind::Utf8 {
        let mut out = Vec::with_capacity(body.len());
        let mut i = 0;
        while i < body.len() {
            if body[i] == b'\r' {
                if i + 1 < body.len() && body[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                out.push(b'\n');
            } else {
                out.push(body[i]);
                i += 1;
            }
        }
        return out;
    }
    let text = match kind {
        TranscodeKind::Utf8 => unreachable!(),
        TranscodeKind::Latin1 => body.iter().map(|b| *b as char).collect(),
        TranscodeKind::Utf16Le => {
            let units: Vec<u16> = body.chunks_exact(2).map(|c| u16::from_le_bytes([c[0],c[1]])).collect();
            String::from_utf16_lossy(&units)
        }
        TranscodeKind::Utf16Be => {
            let units: Vec<u16> = body.chunks_exact(2).map(|c| u16::from_be_bytes([c[0],c[1]])).collect();
            String::from_utf16_lossy(&units)
        }
    };
    normalize_lf(&text).into_bytes()
}

#[test]
fn fuzz_transcoded_source_slices_and_checkpoints() {
    let dir = std::env::temp_dir().join(format!("waypad-fuzz-trans-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("f.bin");
    let mut r = Rng(0x1234_5678_9abc_def0);
    let kinds = [TranscodeKind::Utf8, TranscodeKind::Latin1, TranscodeKind::Utf16Le, TranscodeKind::Utf16Be];
    for case in 0..80 {
        let kind = kinds[case % 4];
        let bom = r.b();
        let mut bytes = Vec::new();
        if bom {
            match kind {
                TranscodeKind::Utf8 => bytes.extend_from_slice(&[0xEF,0xBB,0xBF]),
                TranscodeKind::Utf16Be => bytes.extend_from_slice(&[0xFE,0xFF]),
                _ => bytes.extend_from_slice(&[0xFF,0xFE]),
            }
        }
        let len = r.n(90);
        for _ in 0..len {
            if kind == TranscodeKind::Utf8 {
                // Mix valid UTF-8 with CR/LF and invalid bytes.
                match r.n(8) {
                    0 => bytes.push(b'\r'),
                    1 => bytes.push(b'\n'),
                    2 => bytes.extend_from_slice("é".as_bytes()),
                    3 => bytes.extend_from_slice("日".as_bytes()),
                    _ => bytes.push(r.n(256) as u8),
                }
            } else {
                bytes.push(r.n(256) as u8);
            }
        }
        std::fs::write(&path, &bytes).unwrap();
        let map = MappedFile::open(&path).unwrap();
        let src = TranscodedSource::open(map, kind, bom);
        let exp = expected(&bytes, kind, bom);
        assert_eq!(src.len(), exp.len(), "case {case} kind {kind:?} bom {bom}");
        for _ in 0..30 {
            let a = r.n(exp.len() + 1);
            let b = a + r.n(exp.len() - a + 1);
            assert_eq!(&src.slice(a, b)[..], &exp[a..b], "case {case} slice {a}..{b}");
        }
        // Sequential small windows exercise decoding windows/caches.
        let mut got = Vec::new();
        let mut at = 0;
        while at < exp.len() {
            let end = (at + r.n(50) + 1).min(exp.len());
            got.extend_from_slice(&src.slice(at, end));
            at = end;
        }
        assert_eq!(got, exp, "case {case} sequential");
    }
    // Cross the 32K checkpoint boundary with surrogate/CR states.
    for kind in [TranscodeKind::Utf16Le, TranscodeKind::Utf16Be] {
        for (name, unit) in [
            ("high", 0xD800u16),
            ("cr", 0x000Du16),
            ("lf", 0x000Au16),
            ("a", 0x0061u16),
        ] {
            let mut bytes = Vec::new();
            for i in 0..40_000u16 {
                let u = if i == 32_767 || i == 32_768 { unit } else { 0x0041 + (i % 26) };
                if kind == TranscodeKind::Utf16Le {
                    bytes.extend_from_slice(&u.to_le_bytes());
                } else {
                    bytes.extend_from_slice(&u.to_be_bytes());
                }
            }
            std::fs::write(&path, &bytes).unwrap();
            let map = MappedFile::open(&path).unwrap();
            let src = TranscodedSource::open(map, kind, false);
            let exp = expected(&bytes, kind, false);
            assert_eq!(src.len(), exp.len(), "{kind:?} {name}");
            for a in [0usize, 32_760, 32_766, 32_768, 65_530, 65_540, exp.len().saturating_sub(20)] {
                if a >= exp.len() {
                    continue;
                }
                let b = (a + 100).min(exp.len());
                assert_eq!(&src.slice(a, b)[..], &exp[a..b], "{kind:?} {name} {a}..{b}");
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fuzz_journal_corruption_never_panics() {
    use waypad_core::TextBuffer;
    use std::sync::Arc;
    let mut r = Rng(777);
    let base = "one\ntwo\nthree\nfour\n";
    let mut b = TextBuffer::from_source(Arc::new(base.as_bytes().to_vec()));
    b.insert(waypad_core::Pos::new(1, 1), "X\nY");
    b.delete(waypad_core::Pos::new(0, 1), waypad_core::Pos::new(2, 2));
    let mut good = Vec::new();
    b.write_journal_to(&mut good).unwrap();
    for case in 0..3000 {
        let mut data = if r.b() {
            let cut = r.n(good.len() + 1);
            good[..cut].to_vec()
        } else {
            good.clone()
        };
        if !data.is_empty() && r.b() {
            let flips = 1 + r.n(4);
            for _ in 0..flips {
                let at = r.n(data.len());
                data[at] ^= (r.n(255) + 1) as u8;
            }
        }
        let mut buf = TextBuffer::from_source(Arc::new(base.as_bytes().to_vec()));
        let _ = buf.restore_journal(&data);
        // Random garbage with the magic prefix.
        let mut garbage = waypad_core::piece_table::JOURNAL_MAGIC.to_vec();
        for _ in 0..r.n(80) {
            garbage.push(r.n(256) as u8);
        }
        let mut buf2 = TextBuffer::from_source(Arc::new(base.as_bytes().to_vec()));
        let _ = buf2.restore_journal(&garbage);
        let _ = case;
    }
}
