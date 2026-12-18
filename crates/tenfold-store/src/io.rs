//! Unbuffered (direct) file I/O, so benchmarks and cold reads hit the device instead of
//! the OS page cache. On Windows this uses FILE_FLAG_NO_BUFFERING, which requires
//! sector-aligned buffers, offsets and lengths; `ALIGN` covers 512 B and 4 KiB sectors.

use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::fs::File;
use std::io;
use std::path::Path;
use std::ptr::NonNull;

pub const ALIGN: usize = 4096;

/// Largest single read request, keeps each call well under Windows' u32 limit.
const MAX_REQUEST: usize = 64 << 20;

pub fn round_up(n: usize, to: usize) -> usize {
    // A wrapped size would reach `alloc_zeroed` as zero, which is undefined behaviour.
    n.checked_next_multiple_of(to)
        .expect("round_up overflows usize")
}

/// A heap buffer aligned to `ALIGN`, with a length that is a multiple of `ALIGN`.
pub struct AlignedBuf {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: AlignedBuf owns its allocation exclusively, like Vec<u8>.
unsafe impl Send for AlignedBuf {}
unsafe impl Sync for AlignedBuf {}

impl AlignedBuf {
    pub fn new(len: usize) -> Self {
        let len = round_up(len.max(1), ALIGN);
        let layout = Layout::from_size_align(len, ALIGN).expect("valid layout");
        // SAFETY: layout has non-zero size.
        let ptr = unsafe { alloc_zeroed(layout) };
        let ptr = NonNull::new(ptr).unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        Self { ptr, len }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: ptr is valid for len initialised (zeroed) bytes.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: ptr is valid for len bytes and uniquely borrowed.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        let layout = Layout::from_size_align(self.len, ALIGN).expect("valid layout");
        // SAFETY: allocated in `new` with this exact layout.
        unsafe { dealloc(self.ptr.as_ptr(), layout) }
    }
}

/// Open a file for reads that bypass the OS cache. Other platforms fall back to a
/// normal open (still correct, but reads may be served from cache).
pub fn open_unbuffered(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_NO_BUFFERING: u32 = 0x2000_0000;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_NO_BUFFERING)
            .open(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

/// Positional read. With an unbuffered handle, `offset` and `buf.len()` must be
/// multiples of the sector size.
pub fn read_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    #[cfg(windows)]
    {
        std::os::windows::fs::FileExt::seek_read(file, buf, offset)
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_at(file, buf, offset)
    }
}

/// Read a whole file without the OS cache into `buf`, growing it if needed.
/// Returns the file length; bytes past it in `buf` are unspecified.
pub fn read_file_unbuffered(path: &Path, buf: &mut AlignedBuf) -> io::Result<usize> {
    let file = open_unbuffered(path)?;
    let size =
        usize::try_from(file.metadata()?.len()).map_err(|_| io::Error::other("file too large"))?;
    let need = round_up(size.max(1), ALIGN);
    if buf.len() < need {
        *buf = AlignedBuf::new(need);
    }
    let mut off = 0;
    while off < size {
        let end = (off + MAX_REQUEST).min(need);
        let n = read_at(&file, off as u64, &mut buf.as_mut_slice()[off..end])?;
        if n == 0 {
            break;
        }
        off += n;
    }
    if off < size {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "file shrank while reading",
        ));
    }
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_buffer_is_aligned() {
        let b = AlignedBuf::new(10);
        assert_eq!(b.len(), ALIGN);
        assert_eq!(b.as_slice().as_ptr() as usize % ALIGN, 0);
    }

    #[test]
    fn unbuffered_read_matches_normal_read() {
        let dir = tempfile::tempdir().unwrap();
        for len in [0usize, 1, 4095, 4096, 4097, 300_001] {
            let p = dir.path().join(format!("f{len}"));
            let data: Vec<u8> = (0..len).map(|i| (i * 31) as u8).collect();
            std::fs::write(&p, &data).unwrap();
            let mut buf = AlignedBuf::new(1);
            let n = read_file_unbuffered(&p, &mut buf).unwrap();
            assert_eq!(n, len);
            assert_eq!(&buf.as_slice()[..n], &data[..]);
        }
    }
}
