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

/// Byte offset of every line start (`starts[0] == 0`).
#[derive(Clone, Debug, Default)]
pub struct LineIndex {
    starts: Vec<usize>,
    len: usize,
}

impl LineIndex {
    pub fn build(bytes: &[u8]) -> Self {
        let mut starts = vec![0usize];
        starts.extend(
            bytes
                .iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .map(|(i, _)| i + 1),
        );
        Self {
            starts,
            len: bytes.len(),
        }
    }

    pub fn line_count(&self) -> usize {
        self.starts.len()
    }

    pub fn line_start(&self, line: usize) -> usize {
        self.starts.get(line).copied().unwrap_or(self.len)
    }

    /// Line bytes without the trailing newline.
    pub fn line<'a>(&self, line: usize, bytes: &'a [u8]) -> &'a [u8] {
        let s = self.line_start(line).min(bytes.len());
        let e = self.line_start(line + 1).min(bytes.len());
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
        assert_eq!(lf.index.line_start(2), 8);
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
