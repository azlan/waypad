//! Cheap inspection of (possibly huge) files without loading them:
//! size, line count, UTF-8 validity and binary detection are
//! computed in fixed-size chunks so a multi-gigabyte file costs
//! constant memory.

use std::io::Read;
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileProbe {
    pub len: u64,
    /// Newline count + 1 (an upper bound for the real line count).
    pub lines: u64,
    /// Whole file is valid UTF-8.
    pub utf8: bool,
    /// Contains NUL bytes.
    pub binary: bool,
}

pub fn probe_file(path: &Path) -> std::io::Result<FileProbe> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let mut buf = vec![0u8; 64 * 1024];
    let mut lines = 0u64;
    let mut binary = false;
    let mut utf8 = true;
    // Bytes of a multi-byte sequence split across chunk boundaries.
    let mut carry: Vec<u8> = Vec::new();
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        binary |= chunk.contains(&0);
        lines += chunk.iter().filter(|b| **b == b'\n').count() as u64;
        if utf8 {
            carry.extend_from_slice(chunk);
            match std::str::from_utf8(&carry) {
                Ok(_) => carry.clear(),
                Err(e) => {
                    if e.error_len().is_some() {
                        utf8 = false;
                    } else {
                        let valid = e.valid_up_to();
                        carry.drain(..valid);
                    }
                }
            }
        }
    }
    if utf8 && !carry.is_empty() && std::str::from_utf8(&carry).is_err() {
        utf8 = false;
    }
    Ok(FileProbe {
        len,
        lines: lines.saturating_add(1),
        utf8,
        binary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("waypad-probe-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn probes_text() {
        let dir = temp("text");
        let p = dir.join("a.txt");
        std::fs::write(&p, "one\ntwo\nthree").unwrap();
        let probe = probe_file(&p).unwrap();
        assert_eq!(probe.len, 13);
        assert_eq!(probe.lines, 3);
        assert!(probe.utf8);
        assert!(!probe.binary);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probes_unicode_and_binary() {
        let dir = temp("bin");
        let u = dir.join("u.txt");
        // "é" is a 2-byte sequence; force it across the 64 KiB chunk edge.
        let mut text = "a".repeat(64 * 1024 - 1);
        text.push('é');
        text.push('\n');
        std::fs::write(&u, &text).unwrap();
        let probe = probe_file(&u).unwrap();
        assert!(probe.utf8, "chunk-boundary UTF-8 must not be flagged");
        assert_eq!(probe.lines, 2);

        let b = dir.join("b.bin");
        std::fs::write(&b, [0u8, 159, 146, 150, 0]).unwrap();
        let probe = probe_file(&b).unwrap();
        assert!(probe.binary);
        assert!(!probe.utf8);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
