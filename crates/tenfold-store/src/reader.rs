//! Asynchronous direct reads: a pool of reader threads issues deep-queue unbuffered
//! reads so the disk stays busy while decode threads work on data that already arrived.
//!
//! A synchronous Windows handle serialises its I/O, so queue depth comes from several
//! threads, each with its own handle, each blocked in one large read. Callers `submit`
//! a span and `wait` on the returned `Pending` later. Reader threads never wait on
//! callers, so a caller blocking in `wait` cannot deadlock the pool.
//!
//! Everything here is safe Rust: bounds are checked against the filled buffer, and the
//! callers' spans come from an index that `Store::open` has already validated.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Mutex, OnceLock};

use crate::io::{open_unbuffered, read_at, round_up, AlignedBuf, ALIGN};
use crate::write::pack_name;

/// Reader threads, i.e. the number of reads in flight. Override with `TENFOLD_READERS`.
const DEFAULT_READERS: usize = 16;
/// Idle buffers kept for reuse; avoids a zeroed multi-MiB allocation per read.
const MAX_POOLED: usize = 64;

/// Idle aligned buffers, reused across reads.
static BUFFERS: Mutex<Vec<AlignedBuf>> = Mutex::new(Vec::new());

fn take_buffer(want: usize) -> AlignedBuf {
    let mut pool = BUFFERS.lock().unwrap_or_else(|e| e.into_inner());
    // Best fit: the smallest pooled buffer that is large enough.
    let best = pool
        .iter()
        .enumerate()
        .filter(|(_, b)| b.len() >= want)
        .min_by_key(|(_, b)| b.len())
        .map(|(i, _)| i);
    match best {
        Some(i) => pool.swap_remove(i),
        None => {
            drop(pool);
            AlignedBuf::new(want)
        }
    }
}

fn give_buffer(buf: AlignedBuf) {
    let mut pool = BUFFERS.lock().unwrap_or_else(|e| e.into_inner());
    if pool.len() < MAX_POOLED {
        pool.push(buf);
    }
}

/// The bytes of one completed read. The buffer returns to the pool on drop.
pub struct Filled {
    buf: Option<AlignedBuf>,
    /// Pack offset of the first byte of `buf` (sector aligned).
    base: u64,
    /// Valid bytes in `buf`.
    len: usize,
}

impl Filled {
    /// Pack bytes `[start, end)`, or `None` if they are not wholly inside this read.
    pub fn bytes(&self, start: u64, end: u64) -> Option<&[u8]> {
        let s = usize::try_from(start.checked_sub(self.base)?).ok()?;
        let e = usize::try_from(end.checked_sub(self.base)?).ok()?;
        let buf = self.buf.as_ref()?;
        if s > e || e > self.len {
            return None;
        }
        buf.as_slice().get(s..e)
    }
}

impl Drop for Filled {
    fn drop(&mut self) {
        if let Some(b) = self.buf.take() {
            give_buffer(b);
        }
    }
}

/// A read that is queued or running.
pub struct Pending(Receiver<io::Result<Filled>>);

impl Pending {
    pub fn wait(self) -> io::Result<Filled> {
        self.0
            .recv()
            .unwrap_or_else(|_| Err(io::Error::other("reader pool stopped")))
    }
}

struct Request {
    path: PathBuf,
    /// Identifies the open handle: (store id, pack).
    key: (u64, u32),
    start: u64,
    end: u64,
    reply: Sender<io::Result<Filled>>,
}

struct Pool {
    tx: Sender<Request>,
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        let n = std::env::var("TENFOLD_READERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_READERS);
        let (tx, rx) = channel::<Request>();
        let rx: &'static Mutex<Receiver<Request>> = Box::leak(Box::new(Mutex::new(rx)));
        for i in 0..n {
            std::thread::Builder::new()
                .name(format!("tenfold-reader-{i}"))
                .spawn(move || reader_loop(rx))
                .expect("spawn reader thread");
        }
        Pool { tx }
    })
}

fn reader_loop(rx: &Mutex<Receiver<Request>>) {
    // Handles of the store served last. A request for another store drops them, so
    // handles to deleted stores never linger.
    let mut handles: Vec<((u64, u32), File)> = Vec::new();
    loop {
        // The lock is held only while waiting for the next request.
        let req = match rx.lock().unwrap_or_else(|e| e.into_inner()).recv() {
            Ok(r) => r,
            Err(_) => return,
        };
        if handles.first().is_some_and(|(k, _)| k.0 != req.key.0) {
            handles.clear();
        }
        let result = serve(&req, &mut handles);
        // A dropped `Pending` makes the send fail; the buffer then returns to the pool.
        let _ = req.reply.send(result);
    }
}

fn serve(req: &Request, handles: &mut Vec<((u64, u32), File)>) -> io::Result<Filled> {
    let idx = match handles.iter().position(|(k, _)| *k == req.key) {
        Some(i) => i,
        None => {
            handles.push((req.key, open_unbuffered(&req.path)?));
            handles.len() - 1
        }
    };
    let base = req.start / ALIGN as u64 * ALIGN as u64;
    let want = usize::try_from(round_up(req.end as usize, ALIGN) as u64 - base)
        .map_err(|_| io::Error::other("read too large"))?;
    let need = (req.end - base) as usize;
    let mut buf = take_buffer(want);
    let mut got = 0;
    while got < need {
        let n = read_at(
            &handles[idx].1,
            base + got as u64,
            &mut buf.as_mut_slice()[got..want],
        )?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "pack ended before block end",
            ));
        }
        got += n;
    }
    Ok(Filled {
        buf: Some(buf),
        base,
        len: got,
    })
}

/// Queue an unbuffered read of pack `pack` bytes `[start, end)` of the store in `dir`.
/// `store_id` only keys the reader threads' handle cache.
pub fn submit(dir: &Path, store_id: u64, pack: u32, start: u64, end: u64) -> Pending {
    let (reply, rx) = channel();
    let req = Request {
        path: dir.join("packs").join(pack_name(pack)),
        key: (store_id, pack),
        start,
        end,
        reply,
    };
    // The pool lives for the whole process, so its receiver never closes; if it somehow
    // did, `wait` reports it.
    let _ = pool().tx.send(req);
    Pending(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_match_file_bytes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("packs")).unwrap();
        let data: Vec<u8> = (0..1_000_003usize)
            .map(|i| (i * 7 + i / 251) as u8)
            .collect();
        std::fs::write(dir.path().join("packs").join(pack_name(0)), &data).unwrap();
        let spans = [
            (0u64, 1u64),
            (5, 4096),
            (4095, 4097),
            (100, 700_000),
            (999_000, 1_000_003),
            (0, 1_000_003),
        ];
        let pending: Vec<_> = spans
            .iter()
            .map(|&(s, e)| submit(dir.path(), 1, 0, s, e))
            .collect();
        for (&(s, e), p) in spans.iter().zip(pending) {
            let f = p.wait().unwrap();
            assert_eq!(f.bytes(s, e).unwrap(), &data[s as usize..e as usize]);
            assert!(f.bytes(s, e + ALIGN as u64 * 4096).is_none());
        }
    }

    #[test]
    fn read_past_end_errors() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("packs")).unwrap();
        std::fs::write(dir.path().join("packs").join(pack_name(0)), [1u8; 100]).unwrap();
        assert!(submit(dir.path(), 2, 0, 0, 5000).wait().is_err());
    }
}
