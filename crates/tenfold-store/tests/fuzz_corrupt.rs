//! Deterministic corruption fuzzer for every decoder that reads untrusted bytes.
//!
//! libFuzzer (`fuzz/`) needs nightly and, on Windows, the MSVC ASAN runtime. This file is
//! the portable equivalent: a seeded xorshift mutator over valid seed inputs, the same
//! bodies as the libFuzzer targets (`fuzz/src/lib.rs`), a hang watchdog and an
//! allocation guard. The short run is part of `cargo test`; the long run is `#[ignore]`:
//!
//! ```text
//! TFZ_FUZZ_SECS=600 TFZ_FUZZ_SEED=7 TFZ_FUZZ_TARGET=tfz_decompress \
//!   cargo test --release -p tenfold-store --test fuzz_corrupt fuzz_long -- --ignored --nocapture
//! ```
//!
//! `TFZ_FUZZ_TARGET` is one of the target names below, `store_open`, or unset for all.
//! A crashing, hanging or over-allocating input is saved under `TFZ_FUZZ_OUT` (default
//! `<temp>/tenfold-fuzz`); replay it with `fuzz_replay` (`TFZ_FUZZ_FILE`, `TFZ_FUZZ_TARGET`).

#[path = "../../../fuzz/src/lib.rs"]
mod bodies;

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tenfold_store::codec::{self, Codec};
use tenfold_store::dict::{Dict, DictSet};
use tenfold_store::index::Index;
use tenfold_store::tfz::{self, filter};
use tenfold_store::{clear_thread_caches, scan, Order, ReadMode, Store, WriteOptions, Writer};

// ---------------------------------------------------------------------------------------
// Allocation guard and hang watchdog
// ---------------------------------------------------------------------------------------

/// No single allocation may exceed this: a header must not be able to ask for more.
const ALLOC_LIMIT: usize = 1 << 30;
/// An input that takes longer than this is a hang.
const HANG_AFTER: Duration = Duration::from_secs(20);

struct Guard;

// SAFETY: every method forwards to `System` unchanged; the size check only aborts.
unsafe impl GlobalAlloc for Guard {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if l.size() > ALLOC_LIMIT {
            abort_on_alloc(l.size());
        }
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        if l.size() > ALLOC_LIMIT {
            abort_on_alloc(l.size());
        }
        System.alloc_zeroed(l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        if new > ALLOC_LIMIT {
            abort_on_alloc(new);
        }
        System.realloc(p, l, new)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}

#[global_allocator]
static GUARD: Guard = Guard;

/// The input being run: (target name, seed, bytes). Read by the watchdog and the guard.
static CURRENT: Mutex<(String, u64, Vec<u8>)> = Mutex::new((String::new(), 0, Vec::new()));
/// Milliseconds since `START` at the last heartbeat; 0 while no input is running.
static HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);
static WATCHDOG: AtomicBool = AtomicBool::new(false);

fn start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

fn out_dir() -> PathBuf {
    let dir = std::env::var_os("TFZ_FUZZ_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("tenfold-fuzz"));
    let _ = fs::create_dir_all(&dir);
    dir
}

/// Save the current input and say why we are stopping. Uses `try_lock`: the caller may
/// be inside the allocator while `CURRENT` is held.
fn dump_current(kind: &str) -> String {
    let Ok(cur) = CURRENT.try_lock() else {
        return format!("{kind}: input unavailable");
    };
    let path = out_dir().join(format!("{}-{kind}-seed{}.bin", cur.0, cur.1));
    let _ = fs::write(&path, &cur.2);
    format!(
        "{kind} in {} (seed {}), input saved to {}",
        cur.0,
        cur.1,
        path.display()
    )
}

fn abort_on_alloc(size: usize) -> ! {
    eprintln!("{}", dump_current(&format!("alloc-{size}")));
    std::process::abort();
}

fn spawn_watchdog() {
    if WATCHDOG.swap(true, Ordering::SeqCst) {
        return;
    }
    start();
    std::thread::spawn(|| loop {
        std::thread::sleep(Duration::from_secs(1));
        let beat = HEARTBEAT_MS.load(Ordering::SeqCst);
        if beat == 0 {
            continue;
        }
        let now = start().elapsed().as_millis() as u64;
        if now.saturating_sub(beat) > HANG_AFTER.as_millis() as u64 {
            eprintln!("{}", dump_current("hang"));
            std::process::exit(101);
        }
    });
}

fn heartbeat() {
    HEARTBEAT_MS.store(
        (start().elapsed().as_millis() as u64).max(1),
        Ordering::SeqCst,
    );
}

fn set_current(name: &str, seed: u64, bytes: &[u8]) {
    let mut cur = CURRENT.lock().unwrap();
    cur.0.clear();
    cur.0.push_str(name);
    cur.1 = seed;
    cur.2.clear();
    cur.2.extend_from_slice(bytes);
    drop(cur);
    heartbeat();
}

// ---------------------------------------------------------------------------------------
// Random numbers and mutators
// ---------------------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() >> 16) as usize % n
        }
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    /// A position, half of the time within the first 160 bytes (headers).
    fn pos(&mut self, len: usize) -> usize {
        if self.chance(50) {
            self.below(len.min(160))
        } else {
            self.below(len)
        }
    }
    fn interesting(&mut self, len: usize) -> u64 {
        let l = len as u64;
        let pool = [
            0,
            1,
            2,
            3,
            4,
            7,
            8,
            15,
            16,
            31,
            32,
            48,
            255,
            256,
            0x7FFF,
            0x8000,
            0xFFFF,
            0x1_0000,
            0x10_0000,
            0x100_0000,
            0x7FFF_FFFF,
            0x8000_0000,
            0xFFFF_FFFF,
            u64::MAX,
            l,
            l.wrapping_add(1),
            l.wrapping_sub(1),
            l.wrapping_mul(2),
            self.next() & 0xFFFF,
            self.next(),
        ];
        pool[self.below(pool.len())]
    }
}

const MAX_MUTATED: usize = 400_000;

/// One to four random byte-level edits.
fn mutate(rng: &mut Rng, data: &mut Vec<u8>, donors: &[Vec<u8>]) {
    for _ in 0..1 + rng.below(4) {
        let len = data.len();
        match rng.below(11) {
            0 if len > 0 => {
                let p = rng.pos(len);
                data[p] ^= 1 << rng.below(8);
            }
            1 if len > 0 => {
                let p = rng.pos(len);
                data[p] = rng.next() as u8;
            }
            2 if len > 0 => {
                let p = rng.pos(len);
                data[p] = [0, 1, 0x7F, 0x80, 0xFF, 0x0F, 0xF0, 0x3F, 0xC0][rng.below(9)];
            }
            3 if len >= 4 => {
                let p = rng.pos(len - 3);
                let v = rng.interesting(len) as u32;
                data[p..p + 4].copy_from_slice(&v.to_le_bytes());
            }
            4 if len >= 8 => {
                let p = rng.pos(len - 7);
                let v = rng.interesting(len);
                data[p..p + 8].copy_from_slice(&v.to_le_bytes());
            }
            5 if len < MAX_MUTATED => {
                let p = rng.pos(len + 1);
                let n = 1 + rng.below(16);
                let ins: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
                data.splice(p..p, ins);
            }
            6 if len > 0 => {
                let p = rng.pos(len);
                let n = (1 + rng.below(32)).min(len - p);
                data.drain(p..p + n);
            }
            7 if len > 1 => {
                let from = rng.below(len);
                let n = (1 + rng.below(64)).min(len - from);
                let to = rng.below(len - n + 1);
                data.copy_within(from..from + n, to);
            }
            8 if len > 0 => {
                let keep = rng.below(len);
                data.truncate(keep);
            }
            9 if !donors.is_empty() && len < MAX_MUTATED => {
                let d = &donors[rng.below(donors.len())];
                if !d.is_empty() {
                    let from = rng.below(d.len());
                    let n = (1 + rng.below(64)).min(d.len() - from);
                    let p = rng.pos(len + 1);
                    data.splice(p..p, d[from..from + n].iter().copied());
                }
            }
            10 if len > 1 => {
                let (a, b) = (rng.below(len), rng.below(len));
                data.swap(a, b);
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------------------
// Seeds
// ---------------------------------------------------------------------------------------

fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng::new(seed);
    (0..len).map(|_| r.next() as u8).collect()
}

fn text(len: usize) -> Vec<u8> {
    let mut v = Vec::new();
    let mut i = 0;
    while v.len() < len {
        v.extend_from_slice(
            format!("record {i}: value={} name=item{}\n", i * 7, i % 13).as_bytes(),
        );
        i += 1;
    }
    v.truncate(len);
    v
}

fn strided(len: usize) -> Vec<u8> {
    let mut v = Vec::new();
    let mut i = 0u32;
    while v.len() < len {
        v.extend_from_slice(&(i / 7).to_le_bytes());
        v.extend_from_slice(&[1, 0, 0, 0, (i % 3) as u8, 0, 0, 63]);
        i += 1;
    }
    v.truncate(len);
    v
}

fn heights(len: usize) -> Vec<u8> {
    (0..len / 2)
        .flat_map(|i| (((i as f64 * 0.01).sin() * 3000.0) as i16 as u16).to_le_bytes())
        .collect()
}

/// Representative plain inputs, up to and past the 64 KiB wide-offset threshold.
fn plain_corpus(max: usize) -> Vec<Vec<u8>> {
    let mut mixed = noise(3000, 3);
    mixed.extend_from_slice(&text(6000));
    mixed.extend_from_slice(&noise(1000, 3));
    let all = vec![
        vec![],
        vec![42],
        b"abc".to_vec(),
        b"abababababababababababababababab".to_vec(),
        vec![0u8; 700],
        noise(100, 9),
        noise(5000, 9),
        text(5000),
        text(40_000),
        mixed,
        strided(9000),
        heights(12_000),
        (0..20_000u32).map(|i| (i % 251) as u8).collect(),
        text(90_000),
        strided(150_000),
        heights(80_000),
    ];
    all.into_iter().filter(|d| d.len() <= max).collect()
}

fn with_len(len: usize, rest: &[u8]) -> Vec<u8> {
    let mut v = (len as u32).to_le_bytes().to_vec();
    v.extend_from_slice(rest);
    v
}

/// One parsed tfz section.
struct Sec {
    mode: u8,
    count: u32,
    payload: Vec<u8>,
}

/// A tfz block split into its fixed head (`filter version flags sequences`) and sections.
struct Blk {
    head: Vec<u8>,
    secs: Vec<Sec>,
}

fn parse_blk(block: &[u8]) -> Option<Blk> {
    const HEAD: usize = 7;
    let head = block.get(..HEAD)?.to_vec();
    let mut rest = &block[HEAD..];
    let mut secs = Vec::new();
    while !rest.is_empty() {
        let mode = *rest.first()?;
        let count = u32::from_le_bytes(rest.get(1..5)?.try_into().ok()?);
        let plen = u32::from_le_bytes(rest.get(5..9)?.try_into().ok()?) as usize;
        let payload = rest.get(9..9 + plen)?.to_vec();
        rest = &rest[9 + plen..];
        secs.push(Sec {
            mode,
            count,
            payload,
        });
    }
    Some(Blk { head, secs })
}

fn write_blk(b: &Blk) -> Vec<u8> {
    let mut out = b.head.clone();
    for s in &b.secs {
        out.push(s.mode);
        out.extend_from_slice(&s.count.to_le_bytes());
        out.extend_from_slice(&(s.payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&s.payload);
    }
    out
}

/// Structure-aware mutation of a tfz block: edits payloads, counts, modes and the
/// sequence count while keeping the section framing parseable, so inputs get past the
/// header checks and reach the Huffman and LZ decoders.
fn mutate_blk(rng: &mut Rng, block: &[u8]) -> Vec<u8> {
    let Some(mut b) = parse_blk(block) else {
        return block.to_vec();
    };
    for _ in 0..1 + rng.below(3) {
        let n = b.secs.len();
        if n == 0 {
            break;
        }
        let i = rng.below(n);
        match rng.below(9) {
            0..=2 => {
                // Edit payload bytes; for Huffman sections favour the 140 byte header.
                let s = &mut b.secs[i];
                for _ in 0..1 + rng.below(3) {
                    if s.payload.is_empty() {
                        break;
                    }
                    let p = if s.mode == 1 && rng.chance(50) {
                        rng.below(s.payload.len().min(140))
                    } else {
                        rng.below(s.payload.len())
                    };
                    s.payload[p] = match rng.below(4) {
                        0 => s.payload[p] ^ (1 << rng.below(8)),
                        1 => rng.next() as u8,
                        2 => 0xFF,
                        _ => 0,
                    };
                }
            }
            3 => {
                // Change a count; keep a raw payload consistent half of the time.
                let s = &mut b.secs[i];
                let c = s.count;
                s.count = match rng.below(6) {
                    0 => 0,
                    1 => c.wrapping_add(1),
                    2 => c.wrapping_sub(1),
                    3 => c.wrapping_mul(2),
                    4 => u32::MAX,
                    _ => rng.next() as u32 % 70_000,
                };
                if s.mode == 0 && rng.chance(50) {
                    s.payload.resize(s.count.min(1 << 20) as usize, 0x55);
                }
            }
            4 => {
                // Flip the section mode.
                let s = &mut b.secs[i];
                s.mode = match rng.below(4) {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    _ => rng.next() as u8,
                };
            }
            5 => {
                // Change the sequence count in the head (bytes 3..7).
                let v = match rng.below(4) {
                    0 => 0u32,
                    1 => u32::MAX,
                    2 => b.secs.get(1).map_or(0, |s| s.count).wrapping_add(1),
                    _ => rng.next() as u32 % 5000,
                };
                b.head[3..7].copy_from_slice(&v.to_le_bytes());
            }
            6 => {
                // Swap two sections' bodies.
                let j = rng.below(n);
                let (m, c) = (b.secs[i].mode, b.secs[i].count);
                b.secs[i].mode = b.secs[j].mode;
                b.secs[i].count = b.secs[j].count;
                b.secs[j].mode = m;
                b.secs[j].count = c;
                let (lo, hi) = (i.min(j), i.max(j));
                if lo != hi {
                    let (a, rest) = b.secs.split_at_mut(hi);
                    std::mem::swap(&mut a[lo].payload, &mut rest[0].payload);
                }
            }
            7 => {
                // Flags and version.
                let k = 1 + rng.below(2);
                b.head[k] = match rng.below(3) {
                    0 => b.head[k] ^ 1,
                    1 => 0xFF,
                    _ => rng.next() as u8,
                };
            }
            _ => {
                // Drop or duplicate a section.
                if rng.chance(50) {
                    b.secs.remove(i);
                } else {
                    let s = &b.secs[i];
                    let dup = Sec {
                        mode: s.mode,
                        count: s.count,
                        payload: s.payload.clone(),
                    };
                    b.secs.insert(i, dup);
                }
            }
        }
    }
    write_blk(&b)
}

type Mutator = fn(&mut Rng, &[u8], &[Vec<u8>]) -> Vec<u8>;

/// A fuzz target: the body, its seed inputs and how to mutate them.
struct Target {
    name: &'static str,
    body: fn(&[u8]) -> bool,
    seeds: Vec<Vec<u8>>,
    mutator: Mutator,
}

fn generic(rng: &mut Rng, seed: &[u8], donors: &[Vec<u8>]) -> Vec<u8> {
    let mut v = seed.to_vec();
    mutate(rng, &mut v, donors);
    v
}

/// `[out_len:u32][filter][block]`: mutate the block structurally or the bytes generically.
fn tfz_mutator(rng: &mut Rng, seed: &[u8], donors: &[Vec<u8>]) -> Vec<u8> {
    if seed.len() < 5 || rng.chance(25) {
        return generic(rng, seed, donors);
    }
    let mut out = seed[..4].to_vec();
    out.extend_from_slice(&mutate_blk(rng, &seed[4..]));
    match rng.below(10) {
        0 => {
            // A different output length, often off by a little.
            let n = u32::from_le_bytes(seed[..4].try_into().unwrap());
            let v = match rng.below(4) {
                0 => n.wrapping_add(1),
                1 => n.wrapping_sub(1),
                2 => rng.next() as u32 % (1 << 20),
                _ => n / 2,
            };
            out[..4].copy_from_slice(&v.to_le_bytes());
        }
        1 => out[4] = rng.below(8) as u8,
        2 => mutate(rng, &mut out, donors),
        _ => {}
    }
    out
}

/// `[count:u32][huffman payload]`: edit the length table, stream lengths and streams.
fn huffman_mutator(rng: &mut Rng, seed: &[u8], donors: &[Vec<u8>]) -> Vec<u8> {
    let mut v = seed.to_vec();
    if v.len() > 4 + 140 && rng.chance(60) {
        match rng.below(3) {
            0 => {
                // Edit the code lengths (4 bits per symbol).
                let p = 4 + rng.below(128);
                v[p] = rng.next() as u8;
            }
            1 => {
                // Edit a stream length.
                let p = 4 + 128 + 4 * rng.below(3);
                let x = rng.interesting(v.len()) as u32;
                v[p..p + 4].copy_from_slice(&x.to_le_bytes());
            }
            _ => {
                let p = 4 + 140 + rng.below(v.len() - 144);
                v[p] ^= 1 << rng.below(8);
            }
        }
        if rng.chance(20) {
            mutate(rng, &mut v, donors);
        }
        return v;
    }
    mutate(rng, &mut v, donors);
    v
}

fn tfz_decompress_seeds() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    for data in plain_corpus(200_000) {
        for level in [1, 3, 6, 9, tfz::CM_LEVEL] {
            let enc = tfz::compress(&data, level);
            seeds.push(with_len(data.len(), &enc));
        }
    }
    seeds
}

/// Version-5 blocks (context-mixed sections). The block mutator edits their arithmetic
/// coded payloads, counts and modes, and flips Huffman sections to mode 2 and back.
fn tfz_cm_seeds() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    for data in plain_corpus(100_000) {
        for level in [tfz::CM_LEVEL, tfz::CM_LEVEL + 1] {
            let enc = tfz::compress(&data, level);
            seeds.push(with_len(data.len(), &enc));
        }
    }
    seeds
}

/// Huffman section payloads cut out of real blocks, framed as `[count][payload]`.
fn huffman_seeds(blocks: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    for with in blocks {
        let Some(b) = parse_blk(&with[4..]) else {
            continue;
        };
        for s in b.secs.iter().filter(|s| s.mode == 1) {
            let mut v = s.count.to_le_bytes().to_vec();
            v.extend_from_slice(&s.payload);
            seeds.push(v);
        }
    }
    seeds
}

/// Random picks from a fixed word list: a dictionary of the list shortens every block.
fn vocab_text(len: usize, seed: u64) -> Vec<u8> {
    let words = vocab_words();
    let mut r = Rng::new(seed);
    let mut v = Vec::new();
    while v.len() < len {
        v.extend_from_slice(words[r.below(words.len())].as_bytes());
        v.push(b' ');
    }
    v.truncate(len);
    v
}

fn vocab_words() -> Vec<String> {
    (0..300)
        .map(|i| format!("w{i:03}x{}", i * 7 % 13))
        .collect()
}

fn vocab_dict() -> Vec<u8> {
    vocab_words().join(" ").into_bytes()
}

/// `[dict_len:u16][out_len:u32][dict][block]`, blocks compressed with the dictionary.
fn dict_decompress_seeds() -> Vec<Vec<u8>> {
    let dict = Dict::new(vocab_dict()).unwrap();
    let mut seeds = Vec::new();
    // 90 000 bytes + the dictionary passes the 64 KiB wide-offset threshold.
    for len in [100usize, 700, 5000, 40_000, 90_000] {
        for level in [1, 3, 6, 9] {
            let data = vocab_text(len, len as u64);
            let (enc, _) = tfz::compress_with_dict(&data, level, &dict);
            let mut v = (dict.len() as u16).to_le_bytes().to_vec();
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(dict.as_bytes());
            v.extend_from_slice(&enc);
            seeds.push(v);
        }
    }
    seeds
}

/// `[level:u8][dict_len:u16][dict][input]`.
fn dict_roundtrip_seeds() -> Vec<Vec<u8>> {
    let dict = vocab_dict();
    let mut seeds = Vec::new();
    let mut inputs = plain_corpus(20_000);
    inputs.push(vocab_text(6000, 3));
    for data in inputs {
        for level in [0u8, 2, 5, 8] {
            let mut v = vec![level];
            v.extend_from_slice(&(dict.len() as u16).to_le_bytes());
            v.extend_from_slice(&dict);
            v.extend_from_slice(&data);
            seeds.push(v);
        }
    }
    seeds
}

/// Mutate a `dict_decompress` seed: the block structurally (as `tfz_mutator` does), the
/// dictionary bytes, and the claimed output length.
fn dict_mutator(rng: &mut Rng, seed: &[u8], donors: &[Vec<u8>]) -> Vec<u8> {
    if seed.len() < 7 || rng.chance(25) {
        return generic(rng, seed, donors);
    }
    let dict_len = u16::from_le_bytes([seed[0], seed[1]]) as usize;
    let (Some(dict), Some(block)) = (seed.get(6..6 + dict_len), seed.get(6 + dict_len..)) else {
        return generic(rng, seed, donors);
    };
    let mut dict = dict.to_vec();
    if rng.chance(30) {
        mutate(rng, &mut dict, &[]);
        dict.truncate(usize::from(u16::MAX));
    }
    let mut out_len = u32::from_le_bytes(seed[2..6].try_into().unwrap());
    if rng.chance(15) {
        out_len = rng.next() as u32 % (1 << 20);
    }
    let mut out = (dict.len() as u16).to_le_bytes().to_vec();
    out.extend_from_slice(&out_len.to_le_bytes());
    out.extend_from_slice(&dict);
    out.extend_from_slice(&mutate_blk(rng, block));
    out
}

fn codec_seeds() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    for data in plain_corpus(70_000) {
        for c in [
            Codec::Lz4,
            Codec::Zstd(3),
            Codec::Tfz(3),
            Codec::Tfz(8),
            Codec::Tfz(10),
        ] {
            let (tag, enc) = codec::compress(c, &data).unwrap();
            let mut v = vec![tag as u8];
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&enc);
            seeds.push(v);
        }
    }
    seeds
}

fn sample_index() -> Index {
    use tenfold_store::codec::BlockCodec;
    use tenfold_store::index::{BlockEntry, ChunkEntry, FileEntry};
    Index {
        packs: 2,
        blocks: (0..4)
            .map(|i| BlockEntry {
                pack: i / 2,
                offset: u64::from(i % 2) * 1000,
                clen: 1000,
                ulen: 4000,
                codec: [
                    BlockCodec::Raw,
                    BlockCodec::Lz4,
                    BlockCodec::Zstd,
                    BlockCodec::Tfz,
                ][i as usize],
                dict: 0,
            })
            .collect(),
        chunks: (0..8)
            .map(|i| ChunkEntry {
                block: i / 2,
                offset: (i % 2) * 2000,
                len: 2000,
            })
            .collect(),
        chunk_hashes: (0..8).map(|i| [i as u8; 32]).collect(),
        files: vec![
            FileEntry {
                path: "a/b.txt".into(),
                size: 6000,
                hash: [9; 32],
                chunks: vec![0, 1, 2],
                transform: 0,
                mtime: 0,
            },
            FileEntry {
                path: "c.bin".into(),
                size: 0,
                hash: [3; 32],
                chunks: vec![],
                transform: 0,
                mtime: 0,
            },
        ],
        dicts: Vec::new(),
        slim: false,
    }
}

/// `sample_index` with two dictionaries, used by the last two tfz blocks.
fn sample_dict_index() -> Index {
    use tenfold_store::codec::BlockCodec;
    use tenfold_store::index::DictEntry;
    let mut idx = sample_index();
    idx.blocks[3].dict = 2;
    idx.blocks.push(tenfold_store::index::BlockEntry {
        pack: 1,
        offset: 2000,
        clen: 500,
        ulen: 4000,
        codec: BlockCodec::Tfz,
        dict: 1,
    });
    idx.dicts = vec![
        DictEntry {
            ext: "uasset".into(),
            len: 4096,
            hash: [5; 32],
        },
        DictEntry {
            ext: "txt".into(),
            len: 100,
            hash: [6; 32],
        },
    ];
    idx
}

/// The sample indexes, full and slim (version 5).
fn sample_indexes() -> Vec<Index> {
    let mut out = Vec::new();
    for idx in [Index::default(), sample_index(), sample_dict_index()] {
        let mut slim = idx.clone();
        slim.make_slim();
        out.push(idx);
        out.push(slim);
    }
    out
}

fn index_seeds() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    for idx in sample_indexes() {
        let mut buf = Vec::new();
        idx.encode(&mut buf).unwrap();
        seeds.push(buf);
    }
    seeds
}

/// Uncompressed slim bodies, so mutations reach the column decoder rather than zstd.
fn slim_body_seeds() -> Vec<Vec<u8>> {
    sample_indexes()
        .into_iter()
        .filter(|i| i.slim)
        .map(|i| i.slim_body())
        .collect()
}

fn filter_seeds() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    for data in plain_corpus(20_000) {
        for sel in 0..filter::ALL.len() as u8 {
            let mut v = vec![sel];
            v.extend_from_slice(&data);
            seeds.push(v);
        }
    }
    seeds
}

/// Texture regions of synthetic packages as stored with the plane transform and with the
/// BCn model, headed `id kind blocks_x:u16` (see `bodies::unreal_region_undo`).
fn region_seeds() -> Vec<Vec<u8>> {
    use tenfold_store::unreal::synth::texture_package;
    use tenfold_store::unreal::texture::Bcn;
    use tenfold_store::unreal::transform::{self, Choice};
    let mut seeds = Vec::new();
    for (k, kind) in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5]
        .into_iter()
        .enumerate()
    {
        let orig = texture_package(kind, 128, 64, 3, k as u64);
        for choice in [Choice::Planes, Choice::Model] {
            let mut file = orig.clone();
            let id = transform::apply_choice(&mut file, choice);
            for r in transform::region_table(&file) {
                let bx = u16::try_from(r.blocks_x).unwrap_or(u16::MAX).to_le_bytes();
                let mut v = vec![id, k as u8, bx[0], bx[1]];
                v.extend_from_slice(&file[r.range.clone()]);
                seeds.push(v);
            }
        }
    }
    seeds
}

/// Small synthetic mips headed `kind blocks_x` (see `bodies::bcn_model_roundtrip`).
fn bcn_model_seeds() -> Vec<Vec<u8>> {
    use tenfold_store::unreal::synth::bcn_blocks;
    use tenfold_store::unreal::texture::Bcn;
    let mut seeds = Vec::new();
    for (k, kind) in [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5]
        .into_iter()
        .enumerate()
    {
        for (blocks, bx) in [(64usize, 8u8), (256, 16), (40, 0)] {
            let mut v = vec![k as u8, bx];
            v.extend_from_slice(&bcn_blocks(kind, blocks, blocks as u64));
            seeds.push(v);
        }
    }
    seeds
}

fn roundtrip_seeds() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    for data in plain_corpus(20_000) {
        for level in [0u8, 2, 5, 8, 9, 10] {
            let mut v = vec![level];
            v.extend_from_slice(&data);
            seeds.push(v);
        }
    }
    seeds
}

fn targets() -> Vec<Target> {
    let tfz_seeds = tfz_decompress_seeds();
    let huff = huffman_seeds(&tfz_seeds);
    vec![
        Target {
            name: "tfz_decompress",
            body: bodies::tfz_decompress,
            seeds: tfz_seeds,
            mutator: tfz_mutator,
        },
        Target {
            name: "tfz_cm_decompress",
            body: bodies::tfz_decompress,
            seeds: tfz_cm_seeds(),
            mutator: tfz_mutator,
        },
        Target {
            name: "huffman_decode",
            body: bodies::huffman_decode,
            seeds: huff,
            mutator: huffman_mutator,
        },
        Target {
            name: "codec_decompress",
            body: bodies::codec_decompress,
            seeds: codec_seeds(),
            mutator: generic,
        },
        Target {
            name: "filter_undo",
            body: bodies::filter_undo,
            seeds: filter_seeds(),
            mutator: generic,
        },
        Target {
            name: "unreal_region_undo",
            body: bodies::unreal_region_undo,
            seeds: region_seeds(),
            mutator: generic,
        },
        Target {
            name: "bcn_model_roundtrip",
            body: bodies::bcn_model_roundtrip,
            seeds: bcn_model_seeds(),
            mutator: generic,
        },
        Target {
            name: "index_decode",
            body: bodies::index_decode,
            seeds: index_seeds(),
            mutator: generic,
        },
        Target {
            name: "index_slim_body",
            body: bodies::index_slim_body,
            seeds: slim_body_seeds(),
            mutator: generic,
        },
        Target {
            name: "tfz_roundtrip",
            body: bodies::tfz_roundtrip,
            seeds: roundtrip_seeds(),
            mutator: generic,
        },
        Target {
            name: "tfz_dict_decompress",
            body: bodies::tfz_dict_decompress,
            seeds: dict_decompress_seeds(),
            mutator: dict_mutator,
        },
        Target {
            name: "tfz_dict_roundtrip",
            body: bodies::tfz_dict_roundtrip,
            seeds: dict_roundtrip_seeds(),
            mutator: generic,
        },
    ]
}

// ---------------------------------------------------------------------------------------
// Runner
// ---------------------------------------------------------------------------------------

/// How long or how many inputs to run.
#[derive(Clone, Copy)]
enum Budget {
    Iters(u64),
    Time(Duration),
}

impl Budget {
    fn done(self, iters: u64, t0: Instant) -> bool {
        match self {
            Budget::Iters(n) => iters >= n,
            Budget::Time(d) => iters.is_multiple_of(64) && t0.elapsed() >= d,
        }
    }
}

struct Stats {
    name: &'static str,
    iters: u64,
    accepted: u64,
    secs: f64,
    slowest_ms: u128,
}

impl std::fmt::Display for Stats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:<18} {:>10} inputs in {:>7.1}s ({:>7.0}/s), {:>5.1}% accepted, slowest {} ms",
            self.name,
            self.iters,
            self.secs,
            self.iters as f64 / self.secs.max(1e-9),
            100.0 * self.accepted as f64 / self.iters.max(1) as f64,
            self.slowest_ms
        )
    }
}

fn panic_message(e: &(dyn std::any::Any + Send)) -> String {
    e.downcast_ref::<String>()
        .cloned()
        .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_else(|| "non-string panic".into())
}

/// Fuzz one target. `Err` carries a description of the first crash; the input is saved.
fn run_target(t: &Target, seed: u64, budget: Budget) -> Result<Stats, String> {
    spawn_watchdog();
    let mut rng = Rng::new(seed ^ (t.name.len() as u64 * 0x1234_5678_9ABC));
    let t0 = Instant::now();
    let (mut iters, mut accepted, mut slowest) = (0u64, 0u64, 0u128);

    // Unmutated seeds first: they must be accepted and prove the harness is wired up.
    let mut queue: Vec<Vec<u8>> = t.seeds.clone();
    queue.reverse();
    while !budget.done(iters, t0) {
        let input = match queue.pop() {
            Some(s) => s,
            None => {
                let s = &t.seeds[rng.below(t.seeds.len())];
                (t.mutator)(&mut rng, s, &t.seeds)
            }
        };
        set_current(t.name, seed, &input);
        let started = Instant::now();
        match catch_unwind(AssertUnwindSafe(|| (t.body)(&input))) {
            Ok(ok) => accepted += u64::from(ok),
            Err(e) => {
                let msg = dump_current("panic");
                return Err(format!("{msg}: {}", panic_message(&*e)));
            }
        }
        slowest = slowest.max(started.elapsed().as_millis());
        iters += 1;
    }
    HEARTBEAT_MS.store(0, Ordering::SeqCst);
    Ok(Stats {
        name: t.name,
        iters,
        accepted,
        secs: t0.elapsed().as_secs_f64(),
        slowest_ms: slowest,
    })
}

// ---------------------------------------------------------------------------------------
// Store: mutate index.bin and pack files, then open and read everything
// ---------------------------------------------------------------------------------------

struct StoreImage {
    index: Vec<u8>,
    packs: Vec<Vec<u8>>,
    /// `dicts/NNNNN.dict` files; empty for a store without dictionaries.
    dicts: Vec<Vec<u8>>,
}

/// Build a small multi-pack store and keep its files in memory as pristine images. With
/// `with_dict` the `.txt` files get a vocabulary dictionary, which must end up in use.
fn build_store_image(codec: Codec, base: &Path, with_dict: bool) -> StoreImage {
    let src = base.join(if with_dict { "src-dict" } else { "src" });
    fs::create_dir_all(src.join("d")).unwrap();
    fs::write(src.join("d/text.txt"), text(60_000)).unwrap();
    fs::write(src.join("d/copy.txt"), text(60_000)).unwrap();
    fs::write(src.join("d/words.txt"), vocab_text(60_000, 1)).unwrap();
    fs::write(src.join("d/more-words.txt"), vocab_text(40_000, 2)).unwrap();
    fs::write(src.join("noise.bin"), noise(30_000, 5)).unwrap();
    fs::write(src.join("heights.raw"), heights(50_000)).unwrap();
    fs::write(src.join("strided.bin"), strided(40_000)).unwrap();
    fs::write(src.join("empty"), b"").unwrap();
    fs::write(src.join("one"), b"x").unwrap();
    let (files, skipped) = scan(&src, Order::Path).unwrap();
    assert_eq!(skipped, 0);

    let dir = base.join(format!(
        "img-{}{}",
        codec.to_string().replace(':', "-"),
        if with_dict { "-dict" } else { "" }
    ));
    let mut w = Writer::create(
        &dir,
        WriteOptions {
            codec,
            chunk_avg: 1024,
            block_size: 8192,
            pack_size: 24 * 1024,
            batch_bytes: 64 * 1024,
        },
    )
    .unwrap();
    if with_dict {
        let mut set = DictSet::new();
        set.push("txt", Dict::new(vocab_dict()).unwrap()).unwrap();
        w = w.with_dicts(set);
    }
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();

    let index = fs::read(dir.join("index.bin")).unwrap();
    let decoded = Index::decode(&index).unwrap();
    let n = decoded.packs;
    assert!(n >= 3, "want several packs, got {n}");
    let packs = (0..n)
        .map(|p| fs::read(dir.join("packs").join(format!("{p:05}.pack"))).unwrap())
        .collect();
    let dicts: Vec<Vec<u8>> = (0..decoded.dicts.len())
        .map(|d| fs::read(dir.join("dicts").join(format!("{d:05}.dict"))).unwrap())
        .collect();
    assert_eq!(
        !dicts.is_empty(),
        with_dict,
        "dictionary image must use its dictionary"
    );
    if with_dict {
        assert!(decoded.blocks.iter().any(|b| b.dict != 0));
    }
    StoreImage {
        index,
        packs,
        dicts,
    }
}

/// Fuzz `Store::open` and every read path against a mutated index and mutated packs.
fn run_store(seed: u64, budget: Budget) -> Result<Stats, String> {
    spawn_watchdog();
    let base = tempfile::tempdir().unwrap();
    let mut images: Vec<StoreImage> = [
        (Codec::Tfz(3), false),
        (Codec::Zstd(3), false),
        (Codec::Lz4, false),
        (Codec::Tfz(3), true),
    ]
    .into_iter()
    .map(|(c, d)| build_store_image(c, base.path(), d))
    .collect();
    // The same stores with slim (version 5) indexes.
    for k in 0..images.len() {
        let mut idx = Index::decode(&images[k].index).unwrap();
        idx.make_slim();
        let mut index = Vec::new();
        idx.encode(&mut index).unwrap();
        images.push(StoreImage {
            index,
            packs: images[k].packs.clone(),
            dicts: images[k].dicts.clone(),
        });
    }
    let work = base.path().join("work");
    fs::create_dir_all(work.join("packs")).unwrap();
    let pack_path = |p: usize| work.join("packs").join(format!("{p:05}.pack"));
    let dict_dir = work.join("dicts");

    let mut rng = Rng::new(seed ^ 0x5702E);
    let t0 = Instant::now();
    let (mut iters, mut accepted, mut slowest) = (0u64, 0u64, 0u128);
    let mut dirty: Vec<usize> = Vec::new();
    let mut loaded: Option<usize> = None;
    let index_donors: Vec<Vec<u8>> = images.iter().map(|i| i.index.clone()).collect();

    while !budget.done(iters, t0) {
        let which = rng.below(images.len());
        let img = &images[which];

        // Restore pristine pack files when the image changes or a pack was mutated.
        if loaded != Some(which) {
            for (p, bytes) in img.packs.iter().enumerate() {
                fs::write(pack_path(p), bytes).unwrap();
            }
            loaded = Some(which);
            dirty.clear();
        }
        for p in dirty.drain(..) {
            fs::write(pack_path(p), &img.packs[p]).unwrap();
        }

        let mut index = img.index.clone();
        let mut dicts = img.dicts.clone();
        if !dicts.is_empty() && rng.chance(35) {
            // Wrong dictionary content that the index vouches for (length and hash
            // patched to match): `open` accepts it and blocks decode against it.
            let d = rng.below(dicts.len());
            mutate(&mut rng, &mut dicts[d], &[]);
            if dicts[d].is_empty() {
                dicts[d].push(0);
            }
            dicts[d].truncate(tenfold_store::dict::MAX_DICT_LEN);
            let mut idx = Index::decode(&img.index).unwrap();
            idx.dicts[d].len = dicts[d].len() as u32;
            idx.dicts[d].hash = *blake3::hash(&dicts[d]).as_bytes();
            index.clear();
            idx.encode(&mut index).unwrap();
        } else if rng.chance(85) {
            mutate(&mut rng, &mut index, &index_donors);
        }
        if !dicts.is_empty() && rng.chance(10) {
            // A dictionary file the index does not vouch for: must be refused.
            let d = rng.below(dicts.len());
            mutate(&mut rng, &mut dicts[d], &[]);
        }
        let mut mutated_pack = None;
        if rng.chance(30) {
            let p = rng.below(img.packs.len());
            let mut bytes = img.packs[p].clone();
            mutate(&mut rng, &mut bytes, &[]);
            // Keep it non-empty: an empty pack cannot be mapped at all.
            if bytes.is_empty() {
                bytes.push(0);
            }
            fs::write(pack_path(p), &bytes).unwrap();
            dirty.push(p);
            mutated_pack = Some((p, bytes));
        }
        fs::write(work.join("index.bin"), &index).unwrap();
        // Dictionary files are tiny: rewrite them every time.
        let _ = fs::remove_dir_all(&dict_dir);
        if !dicts.is_empty() {
            fs::create_dir_all(&dict_dir).unwrap();
            for (d, bytes) in dicts.iter().enumerate() {
                fs::write(dict_dir.join(format!("{d:05}.dict")), bytes).unwrap();
            }
        }
        set_current("store_open", seed, &index);

        let started = Instant::now();
        let direct = iters.is_multiple_of(4);
        let res = catch_unwind(AssertUnwindSafe(|| -> bool {
            let Ok(store) = Store::open(&work) else {
                return false;
            };
            let mut buf = Vec::new();
            for i in 0..store.index().files.len() {
                let _ = store.read_file_into(i, &mut buf);
                if direct {
                    let _ = store.read_file_with(i, &mut buf, ReadMode::Direct);
                }
            }
            true
        }));
        match res {
            Ok(ok) => accepted += u64::from(ok),
            Err(e) => {
                let mut msg = dump_current("panic");
                if let Some((p, bytes)) = mutated_pack {
                    let path = out_dir().join(format!("store_open-panic-seed{seed}-pack{p}.bin"));
                    let _ = fs::write(&path, bytes);
                    msg.push_str(&format!(" (pack {p} also mutated: {})", path.display()));
                }
                msg.push_str(&format!(" [image {which}]"));
                return Err(format!("{msg}: {}", panic_message(&*e)));
            }
        }
        if iters.is_multiple_of(256) {
            clear_thread_caches();
        }
        slowest = slowest.max(started.elapsed().as_millis());
        iters += 1;
    }
    HEARTBEAT_MS.store(0, Ordering::SeqCst);
    clear_thread_caches();
    Ok(Stats {
        name: "store_open",
        iters,
        accepted,
        secs: t0.elapsed().as_secs_f64(),
        slowest_ms: slowest,
    })
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Run the selected targets (all when `TFZ_FUZZ_TARGET` is unset) and fail on any crash.
fn run_selected(seed: u64, budget: Budget) {
    let only = std::env::var("TFZ_FUZZ_TARGET").ok();
    let wanted = |name: &str| only.as_deref().is_none_or(|o| o == name);
    let mut failures = Vec::new();
    for t in targets().iter().filter(|t| wanted(t.name)) {
        match run_target(t, seed, budget) {
            Ok(stats) => println!("{stats}"),
            Err(e) => failures.push(format!("{}: {e}", t.name)),
        }
    }
    if wanted("store_open") {
        // Each store input writes files and maps packs, so it costs far more.
        let store_budget = match budget {
            Budget::Iters(n) => Budget::Iters(n / 5),
            time => time,
        };
        match run_store(seed, store_budget) {
            Ok(stats) => println!("{stats}"),
            Err(e) => failures.push(format!("store_open: {e}")),
        }
    }
    assert!(failures.is_empty(), "crashes:\n{}", failures.join("\n"));
}

// ---------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------

/// Quick deterministic pass: the same seeds and mutators as the long run, a fixed number
/// of inputs per target. Guards against regressions of every bug the fuzzer has found.
#[test]
fn fuzz_smoke() {
    run_selected(env_u64("TFZ_FUZZ_SEED", 0xF00D), Budget::Iters(1500));
}

/// Long run for `TFZ_FUZZ_SECS` seconds per target (default 600).
#[test]
#[ignore = "long-running; see the module docs"]
fn fuzz_long() {
    let secs = env_u64("TFZ_FUZZ_SECS", 600);
    run_selected(
        env_u64("TFZ_FUZZ_SEED", 1),
        Budget::Time(Duration::from_secs(secs)),
    );
}

/// Replay one saved input: `TFZ_FUZZ_FILE` through `TFZ_FUZZ_TARGET`.
#[test]
#[ignore = "needs TFZ_FUZZ_FILE and TFZ_FUZZ_TARGET"]
fn fuzz_replay() {
    let path = std::env::var("TFZ_FUZZ_FILE").expect("TFZ_FUZZ_FILE");
    let name = std::env::var("TFZ_FUZZ_TARGET").expect("TFZ_FUZZ_TARGET");
    let input = fs::read(path).unwrap();
    let t = targets()
        .into_iter()
        .find(|t| t.name == name)
        .expect("unknown target");
    println!("accepted: {}", (t.body)(&input));
}

/// Write the seed inputs as a libFuzzer corpus: `TFZ_FUZZ_CORPUS/<target>/seed-N`.
#[test]
#[ignore = "writes files; needs TFZ_FUZZ_CORPUS"]
fn fuzz_write_seed_corpus() {
    let root = PathBuf::from(std::env::var("TFZ_FUZZ_CORPUS").expect("TFZ_FUZZ_CORPUS"));
    for t in targets() {
        let dir = root.join(t.name);
        fs::create_dir_all(&dir).unwrap();
        for (i, s) in t.seeds.iter().enumerate() {
            fs::write(dir.join(format!("seed-{i}")), s).unwrap();
        }
    }
}

/// Every unmutated seed is a valid input and must be accepted by its decoder.
#[test]
fn seeds_are_valid() {
    for t in targets() {
        assert!(!t.seeds.is_empty(), "{}", t.name);
        for (i, s) in t.seeds.iter().enumerate() {
            // The codec seed with tag Raw still decodes; the huffman seeds do too.
            assert!((t.body)(s), "{} seed {i} rejected", t.name);
        }
    }
}

// ---------------------------------------------------------------------------------------
// Regressions: indexes that used to panic, abort or allocate without bound in `Store::open`
// ---------------------------------------------------------------------------------------

/// Write a one-pack store, let `edit` change its decoded index, and try to open it.
fn open_edited(edit: impl FnOnce(&mut Index)) -> anyhow::Result<()> {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), text(20_000)).unwrap();
    let (files, _) = scan(&src, Order::Path).unwrap();
    let dir = tmp.path().join("store");
    let opts = WriteOptions {
        codec: Codec::Zstd(3),
        ..WriteOptions::default()
    };
    let mut w = Writer::create(&dir, opts).unwrap();
    w.add_files(&src, &files).unwrap();
    w.finish().unwrap();

    let mut index = Index::decode(&fs::read(dir.join("index.bin")).unwrap()).unwrap();
    assert!(!index.blocks.is_empty());
    edit(&mut index);
    let mut buf = Vec::new();
    index.encode(&mut buf).unwrap();
    fs::write(dir.join("index.bin"), buf).unwrap();
    Store::open(&dir).map(|_| ())
}

#[test]
fn open_rejects_block_offset_that_overflows() {
    // offset + clen wraps past zero in release builds and used to pass validation.
    let r = open_edited(|i| {
        i.blocks[0].offset = u64::MAX - 4;
        i.blocks[0].clen = 10;
    });
    assert!(r.is_err());
}

#[test]
fn open_rejects_huge_decoded_block_size() {
    // A 4 GiB `ulen` used to be allocated on the first read.
    let r = open_edited(|i| {
        i.blocks[0].ulen = u32::MAX;
        for c in &mut i.chunks {
            c.len = 1;
            c.offset = 0;
        }
        // Keep the file size consistent with its chunks, or another check rejects it.
        let n = i.files[0].chunks.len() as u64;
        i.files[0].size = n;
    });
    assert!(r.is_err());
}

#[test]
fn open_rejects_absurd_pack_count() {
    // `packs` sized a Vec up front: u32::MAX entries is tens of GiB.
    let r = open_edited(|i| i.packs = u32::MAX);
    assert!(r.is_err());
}

#[test]
fn writer_refuses_blocks_the_reader_would_reject() {
    let tmp = tempfile::tempdir().unwrap();
    for (block_size, chunk_avg) in [(32 << 20, 16 * 1024), (256 * 1024, 8 << 20)] {
        let opts = WriteOptions {
            block_size,
            chunk_avg,
            ..WriteOptions::default()
        };
        assert!(Writer::create(&tmp.path().join("s"), opts).is_err());
    }
}
