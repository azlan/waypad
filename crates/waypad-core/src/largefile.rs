//! Memory-mapped read-only access to large files plus a line index.
//!
//! This is the storage half of a future virtualized view: the file is
//! never copied into RAM (the kernel pages it in), and the line index
//! maps logical lines to byte offsets so a view can render any window
//! of a multi-gigabyte file with constant memory.

use std::io;
use std::ops::Deref;
use std::path::Path;

/// Read-only `mmap` of a file. The mapping is released on drop.
pub struct MappedFile {
    ptr: *const u8,
    len: usize,
    _file: std::fs::File,
}

// The mapping is immutable, so sharing it across threads is sound.
unsafe impl Send for MappedFile {}
unsafe impl Sync for MappedFile {}

impl MappedFile {
    pub fn open(path: &Path) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len() as usize;
        if len == 0 {
            return Ok(Self {
                ptr: std::ptr::NonNull::<u8>::dangling().as_ptr(),
                len: 0,
                _file: file,
            });
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            ptr: ptr as *const u8,
            len,
            _file: file,
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Deref for MappedFile {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        if self.len > 0 {
            unsafe {
                libc::munmap(self.ptr as *mut libc::c_void, self.len);
            }
        }
    }
}

impl crate::piece_table::ByteSource for MappedFile {
    fn len(&self) -> usize {
        self.len
    }

    fn slice(&self, start: usize, end: usize) -> &[u8] {
        let s = start.min(self.len);
        let e = end.min(self.len).max(s);
        &self[s..e]
    }
}

/// Lines per index block: `block_starts[k]` is the byte offset of
/// line `k * LINE_BLOCK_LINES`.
pub const LINE_BLOCK_LINES: usize = 1024;

/// Chunked line index over a byte slice.
///
/// Only block starts are stored (8 bytes per 1024 lines: a 4 GB,
/// 50M-line file indexes in ~400 KB instead of ~400 MB). A lookup
/// scans at most one block forward from its start.
#[derive(Clone, Debug, Default)]
pub struct LineIndex {
    block_starts: Vec<usize>,
    lines: usize,
    len: usize,
}

/// Index of the first `\n` in `bytes[from..]`, scanning a word at
/// a time (SWAR zero-byte detection on `w ^ 0x0A..`).
pub(crate) fn next_newline(bytes: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 8 <= bytes.len() {
        let w = u64::from_le_bytes(bytes[i..i + 8].try_into().unwrap());
        let x = w ^ 0x0A0A_0A0A_0A0A_0A0A;
        let found = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
        if found != 0 {
            return Some(i + (found.trailing_zeros() / 8) as usize);
        }
        i += 8;
    }
    bytes[i..].iter().position(|b| *b == b'\n').map(|p| i + p)
}

impl LineIndex {
    pub fn build(bytes: &[u8]) -> Self {
        let mut block_starts = vec![0usize];
        let mut lines = 1usize;
        let mut pos = 0usize;
        while let Some(nl) = next_newline(bytes, pos) {
            lines += 1;
            if lines % LINE_BLOCK_LINES == 1 {
                block_starts.push(nl + 1);
            }
            pos = nl + 1;
        }
        Self {
            block_starts,
            lines,
            len: bytes.len(),
        }
    }

    pub fn line_count(&self) -> usize {
        self.lines
    }

    /// Byte offset of `line`'s start, scanning from its block start
    /// (at most `LINE_BLOCK_LINES` newlines). Lines at or past the
    /// end map to the total length.
    pub fn line_start(&self, bytes: &[u8], line: usize) -> usize {
        if line >= self.lines || self.block_starts.is_empty() {
            return self.len;
        }
        let block = line / LINE_BLOCK_LINES;
        let mut pos = self.block_starts[block];
        let mut remaining = line - block * LINE_BLOCK_LINES;
        while remaining > 0 {
            match next_newline(bytes, pos) {
                Some(nl) => {
                    pos = nl + 1;
                    remaining -= 1;
                }
                None => return self.len,
            }
        }
        pos.min(self.len)
    }

    /// Line bytes without the trailing newline.
    pub fn line<'a>(&self, line: usize, bytes: &'a [u8]) -> &'a [u8] {
        let s = self.line_start(bytes, line).min(bytes.len());
        let e = self.line_start(bytes, line + 1).min(bytes.len());
        let e = if e > s && bytes.get(e - 1) == Some(&b'\n') {
            e - 1
        } else {
            e
        };
        &bytes[s..e.max(s)]
    }
}

/// Mapped file + line index, the read-only source for large documents.
pub struct LargeFile {
    pub map: MappedFile,
    pub index: LineIndex,
}

impl LargeFile {
    pub fn open(path: &Path) -> io::Result<Self> {
        let map = MappedFile::open(path)?;
        let index = LineIndex::build(&map);
        Ok(Self { map, index })
    }

    pub fn line(&self, line: usize) -> &[u8] {
        self.index.line(line, &self.map)
    }

    /// Lossy UTF-8 text of a line window.
    pub fn text_lines(&self, first: usize, count: usize) -> String {
        let mut out = String::new();
        for line in first..(first + count).min(self.index.line_count()) {
            out.push_str(&String::from_utf8_lossy(self.line(line)));
            out.push('\n');
        }
        out
    }
}

/// Windowed view over a [`LargeFile`]: only the visible lines are
/// decoded per frame, so navigating a multi-gigabyte file costs
/// O(window), not O(file).
pub struct LineView {
    pub file: LargeFile,
    /// First visible line.
    pub top: usize,
    /// Visible height in lines.
    pub height: usize,
}

impl LineView {
    pub fn open(path: &Path, height: usize) -> io::Result<Self> {
        Ok(Self {
            file: LargeFile::open(path)?,
            top: 0,
            height: height.max(1),
        })
    }

    pub fn line_count(&self) -> usize {
        self.file.index.line_count()
    }

    /// Furthest top line that still fills the window.
    pub fn max_top(&self) -> usize {
        self.line_count().saturating_sub(self.height)
    }

    pub fn scroll(&mut self, delta_lines: isize) {
        let t = self.top as isize + delta_lines;
        self.top = t.clamp(0, self.max_top() as isize) as usize;
    }

    pub fn goto(&mut self, line: usize) {
        self.top = line.min(self.max_top());
    }

    /// Decoded text of the visible window (lossy), one entry per line.
    pub fn window(&self) -> Vec<String> {
        let end = (self.top + self.height).min(self.line_count());
        (self.top..end)
            .map(|l| String::from_utf8_lossy(self.file.line(l)).into_owned())
            .collect()
    }

    /// Is the window showing the last line?
    pub fn at_end(&self) -> bool {
        self.top >= self.max_top()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str, content: &[u8]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("waypad-lg-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.txt");
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn maps_and_indexes() {
        let p = temp_file("idx", b"one\ntwo\nthree\n");
        let lf = LargeFile::open(&p).unwrap();
        assert_eq!(lf.map.len(), 14);
        assert_eq!(lf.index.line_count(), 4); // trailing empty line
        assert_eq!(lf.line(0), b"one");
        assert_eq!(lf.line(1), b"two");
        assert_eq!(lf.line(2), b"three");
        assert_eq!(lf.line(3), b"");
        assert_eq!(lf.index.line_start(&lf.map, 2), 8);
        assert_eq!(lf.text_lines(1, 2), "two\nthree\n");
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn empty_and_no_newline() {
        let p = temp_file("empty", b"");
        let lf = LargeFile::open(&p).unwrap();
        assert!(lf.map.is_empty());
        assert_eq!(lf.index.line_count(), 1);
        assert_eq!(lf.line(0), b"");
        let p = temp_file("nonl", b"abc");
        let lf = LargeFile::open(&p).unwrap();
        assert_eq!(lf.index.line_count(), 1);
        assert_eq!(lf.line(0), b"abc");
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn chunked_index_matches_naive_and_is_actually_chunked() {
        let mut cases: Vec<Vec<u8>> = vec![
            b"".to_vec(),
            b"a".to_vec(),
            b"a\n".to_vec(),
            b"\n\n\n".to_vec(),
            b"one\r\ntwo\r\nthree".to_vec(),
            vec![b'x'; 100_000],
        ];
        // 5000 lines of varying length (empties included), with
        // and without a trailing newline: crosses several blocks.
        let mut gen = String::new();
        for i in 0..5000 {
            if i % 97 != 0 {
                gen.push_str(&format!("line {i} {}\n", "x".repeat(i % 13)));
            }
        }
        cases.push(gen.as_bytes().to_vec());
        cases.push(gen.trim_end_matches('\n').as_bytes().to_vec());
        for bytes in &cases {
            let idx = LineIndex::build(bytes);
            let mut starts = vec![0usize];
            for (i, b) in bytes.iter().enumerate() {
                if *b == b'\n' {
                    starts.push(i + 1);
                }
            }
            assert_eq!(idx.line_count(), starts.len(), "count for {bytes:?}…");
            assert!(
                idx.block_starts.len() <= starts.len() / LINE_BLOCK_LINES + 1,
                "index must stay chunked"
            );
            for (ln, s) in starts.iter().enumerate() {
                assert_eq!(idx.line_start(bytes, ln), *s, "line {ln}");
                let e = starts.get(ln + 1).copied().unwrap_or(bytes.len());
                let want = &bytes[*s..e.min(bytes.len())];
                let want = if want.last() == Some(&b'\n') {
                    &want[..want.len() - 1]
                } else {
                    want
                };
                assert_eq!(idx.line(ln, bytes), want, "line bytes {ln}");
            }
            assert_eq!(idx.line_start(bytes, starts.len()), bytes.len());
        }
        // The big case really is chunked: 5000 lines, a handful of blocks.
        let idx = LineIndex::build(&cases[cases.len() - 2]);
        assert!(
            idx.block_starts.len() <= 6,
            "blocks: {}",
            idx.block_starts.len()
        );
    }

    /// 1 GiB on tmpfs (`std::env::temp_dir`): index build time and
    /// size. Ignored by default; run with `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn big_file_index_build_perf() {
        use std::io::Write;
        let path = std::env::temp_dir().join("waypad-big1g.txt");
        let want = 1u64 << 30;
        let have = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if have < want {
            let mut f = std::fs::File::create(&path).unwrap();
            let mut w = std::io::BufWriter::new(&mut f);
            let mut n = 0u64;
            let mut i = 0u64;
            while n < want {
                let line = format!("line {i} {}\n", "x".repeat(60));
                w.write_all(line.as_bytes()).unwrap();
                n += line.len() as u64;
                i += 1;
            }
            w.flush().unwrap();
        }
        let map = MappedFile::open(&path).unwrap();
        let t = std::time::Instant::now();
        let idx = LineIndex::build(&map);
        let dt = t.elapsed();
        let mbps = map.len() as f64 / dt.as_secs_f64() / 1e6;
        eprintln!(
            "{} bytes, {} lines, {} blocks ({} B index), build {:?} ({mbps:.0} MB/s)",
            map.len(),
            idx.line_count(),
            idx.block_starts.len(),
            idx.block_starts.len() * 8,
            dt
        );
        // Spot-check lookups at block boundaries (the last line is
        // the trailing empty line after the final newline).
        for ln in [
            0usize,
            1023,
            1024,
            1025,
            idx.line_count() / 2,
            idx.line_count() - 2,
        ] {
            let s = idx.line_start(&map, ln);
            assert!(map[s..].starts_with(b"line "), "line {ln}");
        }
        assert_eq!(idx.line_start(&map, idx.line_count() - 1), map.len());
    }

    #[test]
    fn line_view_is_windowed() {
        let content: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let p = temp_file("view", content.as_bytes());
        let mut v = LineView::open(&p, 10).unwrap();
        assert_eq!(v.line_count(), 101); // trailing empty line
        assert_eq!(v.window()[0], "line 0");
        assert_eq!(v.window().len(), 10);
        v.scroll(5);
        assert_eq!(v.top, 5);
        assert_eq!(v.window()[0], "line 5");
        // Clamped at both ends.
        v.scroll(-100);
        assert_eq!(v.top, 0);
        v.scroll(10_000);
        assert_eq!(v.top, v.max_top());
        assert_eq!(v.top, 91);
        assert!(v.at_end());
        v.goto(1000);
        assert_eq!(v.top, 91);
        v.goto(3);
        assert_eq!(v.window()[0], "line 3");
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn missing_file_errors() {
        assert!(LargeFile::open(Path::new("/nonexistent/waypad")).is_err());
    }
}
