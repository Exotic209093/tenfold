# Architecture

All components are Rust. The goal is two numbers on real data:

- **SIZE**: logical bytes / stored bytes ≥ 10x.
- **SPEED**: time to read the files natively / time to read them from tenfold ≥ 10x.

## What "10x speed" can and cannot mean

Speed comes from three effects:

1. **Fewer bytes from disk.** At 10x size reduction the disk moves a tenth of the data.
   This helps whenever the disk, not the CPU, is the bottleneck: SATA SSDs, HDDs,
   network storage, cold reads.
2. **No per-file overhead.** On Windows, opening a small file costs far more than
   reading it: NTFS metadata, the file-system filter stack, antivirus scanning. The
   store keeps data in a few large memory-mapped packs, so reading 500k small files is
   a sequence of in-memory lookups.
3. **Decode faster than the disk.** LZ4 decodes at several GB/s per core and zstd at
   about 1 GB/s per core. Across 16 threads that is beyond NVMe throughput.

It cannot make a single cold 4 KiB random read 10x faster than the device latency.
Once tenfold is mounted as a filesystem, the per-file overhead in (2) partly comes
back. That is why the speed target is measured both raw (library reads) and through
the mount.

## Components

```
crates/tenfold-store   storage engine (library)
crates/tenfold         CLI: ingest, restore, stats, bench
crates/tenfold-probe   compressibility survey of a folder
```

### tenfold-store (M1, built)

- **Chunking**: FastCDC v2020, average 16 KiB (min 4, max 64).
- **Identity**: BLAKE3-256 per chunk; each chunk is stored once.
- **Blocks**: new chunks are packed into ~256 KiB blocks, so neighbouring data
  compresses together. Files are packed grouped by extension by default.
- **Codecs**: zstd (any level) or LZ4 per block. A block that saves under 3% is stored
  raw and read straight out of the memory map (zero decode cost for media).
- **Packs**: append-only `packs/NNNNN.pack` files, rolled at 1 GiB, memory-mapped on read.
- **Index**: one binary `index.bin` (blocks, chunks, files with whole-file BLAKE3),
  written to a temp file, synced, then renamed, so a crash never leaves a half-index.
  A store that is only read can use the slim form (format 5, below).
- **Read path**: per-thread LRU of 16 decoded blocks; every cross-reference validated
  at open, so a corrupt or hostile store errors instead of panicking or escaping the
  restore folder.

### Slim index (format 5, `index.rs`, `slim.rs`)

Only two things use a chunk's BLAKE3: the writer's dedup map (`Writer::with_index`, which
`update` reaches through `Writer::open_append`) and `gc`, which only carries the hashes
over. Reads, restore (including `--resume`, which checks whole-file hashes), verify,
repack (it hashes chunks again from the decoded data), the mount, `stats --dedup` (file
hashes and chunk ids only) and `manifest`/`fetch`/`serve` never read them. On the ARK
store they are 331 MB of a 551 MB index. mtimes are only for `update` too.

So the index can drop both for a store that will only be read or shared. Format 5 keeps
per-file BLAKE3 (what verifies a restore) and codes everything else column by column:
deltas against what a writer would have produced next (next chunk id, end of the previous
chunk in its block, end of the previous block in its pack), zigzag LEB128, paths
front-coded, then one zstd:19 frame. A writer's deltas are almost all zero. In memory the
chunk hashes now live in `Index::chunk_hashes` (empty when slim), so a slim index also
opens in less memory.

| ARK store (128,255 files, 10.35 M chunks) | index.bin | `stats` wall time | peak memory |
| --- | --- | --- | --- |
| format 3, before this change | 550.7 MB | 0.43-0.46 s | 1,091 MB |
| format 3, after | 550.7 MB | 0.43-0.46 s | 1,091 MB |
| format 5 (slim) | 22.1 MB (24.9x smaller) | 0.43-0.50 s | 331 MB |

`stats` without flags is `Store::open` plus a summary; measured on a copy of the index
with sparse placeholder packs of the real sizes (open maps them and reads none), five
warm runs each, interleaved, while another program used the machine: times are noisy,
memory is not.
Converting takes 13.7 s (zstd:19 over the 77.7 MB body). `stats --dedup --by-ext` prints the
same report from either form.

- Hostile input: the header's body length must be at most 64x the frame plus 16 MiB and
  the frame is decoded streaming, so the buffer grows only with real output; every count
  is bounded by the bytes left in its section (one byte per element at least) before
  anything is allocated. `tests/hostile_store.rs`, the `index_slim_body` fuzz target
  (libFuzzer and `fuzz_corrupt.rs`, which also opens slim store images) and property
  tests cover it.
- Refusals: `update` (and anything else that appends through `Writer::open_append`)
  fails with "update needs chunk hashes, which this store's slim index (format 5) leaves
  out". `gc` works and keeps the store slim. `repack` of a slim store writes a full index
  unless `--slim-index` is given.
- Paths: `tenfold slim <store> [--verify]` converts in place through `commit_index`
  (`index.prev` kept until the reopened index equals the one written, rolled back
  otherwise) and refreshes the `index.bin` entry of `manifest.json` if there is one (a
  manifest written before shows the shorter index as incomplete in `manifest --check`).
  `ingest --slim-index` and `repack --slim-index` write it directly. Versions 1-4 read
  as before, and stores without `--slim-index` are still written as version 3/4.

### Hardware gauge (`tenfold gauge <large file>`)

Measures, without the OS cache: sequential disk read (1 MiB requests, one unbuffered
handle per thread), 4 KiB random read latency at queue depth 1, memory copy bandwidth,
and per-codec ratio, encode and decode speed on a sample of the file. It then prints the
**roofline** for each codec:

```
roofline = min(disk_seq × ratio, decode speed on all cores, memory copy bandwidth)
```

The roofline is the fastest any implementation of that codec can read this data on this
machine. Engine work aims to reach it; codec work aims to raise it.

Early codec numbers on a 32 MiB ARK map slice (Ryzen 7 9800X3D, 256 KiB blocks):
LZ4 1.89x at 4.4 GB/s per core; zstd:3 2.97x at 1.3 GB/s per core (~10 GB/s all cores).
On a ~7 GB/s NVMe drive, zstd is then decode-bound at roughly 1.4x native, which is why
a custom codec with zstd-like ratio and LZ4-like decode speed is on the roadmap.

### tfz codec (`crates/tenfold-store/src/tfz`)

tenfold's own block codec. LZ77 with a repeat offset; the parse is split into four
streams so each is coded on its own:

| Stream | Coding |
| --- | --- |
| literals | length-limited (11-bit) canonical Huffman, 6 interleaved streams, 4 symbols per 64-bit load, separate length and symbol tables |
| tokens (1 byte per match: rep flag, literal run, match length) | same Huffman coder |
| offsets | 2 or 3 raw bytes |
| extras (long runs and lengths) | LEB128 |

Encoder levels 1-9 trade hash-chain depth and lazy matching for ratio. The decoder is
safe Rust: corrupt blocks return an error or wrong bytes (caught by BLAKE3), never UB;
a test mutates compressed blocks 6,000 times to check this.

v0 results, single core, 256 KiB blocks, 64 MiB samples (ratio / decode GB/s):

| Data | zstd:3 | zstd:9 | tfz:3 |
| --- | --- | --- | --- |
| ARK map, start of file | 2.60 / 1.27 | 2.99 / 1.53 | 2.91 / 1.21 |
| ARK map, at 512 MiB | 4.88 / 2.78 | 5.09 / 3.25 | 4.95 / 2.72 |
| ARK terrain uasset | 15.9 / 3.56 | 18.1 / 4.78 | 15.4 / 3.93 |

So v0 sits at about zstd:9's ratio on map data with zstd:3's decode speed. Profiling
(`profile_phases` test) shows the sequence loop dominates: half of all matches are 4-7
bytes and token-dependent branches mispredict. Next steps: entropy-code offsets, three
repeat offsets, two-phase decode (decode all sequences branch-light, then copy), and a
wider match-length field.

### Shared dictionaries (`dict.rs`, tfz `compress_with_dict`)

A dictionary is a byte string placed in front of a block as match history: the LZ
matcher indexes it and offsets may reach into it, but its bytes are never stored in the
block (flag `FLAG_DICT = 2` in the block header; offsets stay 3 bytes, so
`dict + block <= 16 MiB`). The encoder also compresses the block without the
dictionary and keeps the smaller, so a dictionary never costs space. Decoding copies
the dictionary into a per-thread window once and reuses it for blocks of the same
dictionary.

- `dict::train` is a basic COVER: 8-byte substrings are counted by how many samples
  contain them, 256-byte segments are picked greedily (lazy heap) with already-covered
  substrings discounted, and the best segment ends up last. `train_set` does this per
  file extension from block-sized pieces of the source files.
- Store format: `dicts/NNNNN.dict` plus index version 3 (per-block `dict:u16`, a
  dictionary table with length, BLAKE3 and extension). Only dictionaries some block kept
  are written. A store without dictionaries is still written as version 2, byte for byte
  as before, and version 1/2 stores read unchanged. `Store::open` checks each dictionary
  file's length and hash and that only tfz blocks name one.
- CLI: `ingest/bench --codec tfz:N --dict-kib 32 [--dict-ext uasset,txt]`, and
  `dict-bench` for held-out measurement (see `results/dictionaries.md`).
- Measured (held out, tfz:3): 3-4% on small UE4 `.uasset` blocks (64 KiB; 128 KiB
  dictionary), 9-26% on Silesia text/XML at 4-16 KiB. zstd's own trainer is as good or
  better on several sets, especially with 64 KiB dictionaries, so the trainer is the
  weak part. Without dictionaries tfz is behind zstd at 4 KiB blocks (per-block section
  headers cost about 60 bytes).
#### Cold-archive levels 10-12 (`tfz/cm.rs`, format version 6)

Levels 10-12 trade decode speed for the smallest size. A section may use mode 2: bitwise
binary arithmetic coding (12-bit probabilities) with four adaptive context models mixed
by an online-trained logistic mixer. Counters have an adaptive rate (about 1/(n+1.5),
capped), one cache line per model per nibble.

| Section | Contexts |
| --- | --- |
| literals | previous 2 and 3 output bytes; the byte one repeat-offset back (the "match byte", which sees record strides) with the position in the literal run, alone and with the previous byte. Decoded interleaved with the parse, since the contexts are output bytes |
| tokens, offset planes | order 0, previous 2 and 3 bytes of the section; the plane before (offset hi/top planes) with the previous byte |
| extras | the owning token (rep kind, literal-run and match-length codes), byte index in the LEB128 field, earlier fields of the same type; decoded by walking the tokens |

A section is only context-mixed if it beats the best of raw/Huffman by 1/16 and saves
enough bytes per symbol (`cm_min_saving`: 0.06 at level 10, 0.03 at 11, none at 12).
Decoding costs about the same per mixed symbol whatever it saves, so this keeps mixing
where it pays: on game data literals save 0.1-0.2 bytes each, token and extras sections
often under 0.1.

Version 6 (2026-12-18) replaced version 5 for speed: the final APM stage, an order-1
literal input and an order-1 plane input were removed (each cost under 0.4% in size), and
the coder borrows each table's line once per nibble. Version-5 blocks are not read.
Two other ideas measured slower and were dropped: predicting both possible next bits
while the current one is coded (twice the work, the chain was not the limit) and a 32-bit
mixer dot product (its reduction lengthened the per-bit chain). The block parse is priced with order-1
literal prices scaled down (`lit_scales`): the mixing coder codes literals so much more
cheaply than Huffman that a Huffman-priced parse wastes matches on them. The best scale
depends on the data, so level 10 tries one, 11 two and 12 three (plus deeper matching) and
keeps the smallest block; a plain level-9 block is always a candidate, so levels 10-12 are
never larger than level 9. Levels 1-9 still write version 4; the decoder reads both, and
mode 2 is an error in a version-4 block.

Cost: about 100 ns per mixed byte on one core (Huffman: under 1 ns), bounded by the work
per bit more than by the bit-to-bit chain (encoding the same model runs at 85 ns per byte).
Output speed therefore depends on how many symbols are mixed. Measured at 4 MiB blocks, one
core, 16 MiB samples (version 5 in brackets):

| Sample | tfz:9 | tfz:10 | tfz:12 |
| --- | --- | --- | --- |
| Ragnarok map, start | 11.27x, 2.4 GB/s | 13.98x, 40 MB/s (14.04x, 30) | 14.13x, 37 MB/s (14.17x, 31) |
| Ragnarok map @512 MiB | 5.49x, 1.9 GB/s | 6.40x, 21 MB/s (6.42x, 18) | 6.46x, 20 MB/s (6.47x, 19) |
| BASE_ExtraResourcesContainer_2 SM4 | 57.3x, 11.6 GB/s | 63.93x, 360 MB/s (64.66x, 253) | 64.16x, 390 MB/s |

Encoding is 1-5 MB/s. Use it where size matters and reads are rare.

### Cold read path (`reader.rs`, `ReadMode::Direct`)

A synchronous Windows handle serialises its I/O, so queue depth needs several handles.
A pool of 16 reader threads (`TENFOLD_READERS`), each with its own unbuffered handle, serves
read requests of up to 8 MiB (adjacent blocks of one pack). Each decode thread plans the
spans its 32 MiB part needs, keeps the next 3 queued (`READ_AHEAD`), and decodes a span
the moment it lands, so disk and cores work at the same time. Buffers are pooled; every
span is bounds-checked against the validated index. No `unsafe` beyond the existing
aligned allocation. IoRing was not used: the pool reaches the same depth in safe Rust.

`tenfold bench` keeps the native cold baseline as 16 threads x 8 MiB unbuffered reads, which is
already queue depth 16 with nothing to overlap; `tenfold gauge` prints a queue-depth x
request-size sweep, and the roofline uses its best point as the disk ceiling.

## Roadmap

| Milestone | Work | Targets which number |
| --- | --- | --- |
| M1 | Store engine, CLI, bench (done) | baseline for both |
| M2 | Format-aware transforms: inflate deflate streams inside zip/jar/docx/xlsx/png/pdf and git packs, store the raw content, rebuild bit-exact on read | SIZE (65% of stored bytes on the dev sample) |
| M3 | Trained zstd dictionaries per file type; similarity grouping of chunks; long-range matching for cold blocks (similarity grouping measured and dropped for game data: under 1% of the ARK store, see `docs/dedup.md`) | SIZE |
| M4 | Two-tier storage: LZ4 on write, background recompression of cold blocks to zstd high levels | SIZE without write latency |
| M5 | Mount: WinFsp (Windows) and FUSE (Linux) with read-ahead and a shared decoded-block cache | SPEED as users feel it |
| M6 | Writes, deletes, garbage collection of unreferenced chunks, crash consistency tests | Safety |
| M7 | JPEG (Lepton-style) and other lossless media recompression | SIZE on media |

## Measurement rules

- Every benchmark verifies every restored file against its BLAKE3 hash.
- Report the data mix with every ratio. A ratio without the mix is not a result.
- Report warm-cache and cold-cache numbers separately; never mix them.
