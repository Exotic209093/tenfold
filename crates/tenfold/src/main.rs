//! tenfold CLI.

mod corpus;
mod gauge;
mod progress_line;
mod replay;
mod study;
mod umap_probe;
mod unreal_probe;

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use progress_line::ProgressLine;
use rayon::prelude::*;
use serde::Serialize;
use tenfold_share::keep_awake::KeepAwake;
use tenfold_share::limit::{from_kib, RateLimit};
use tenfold_share::serve::{random_token, ServeEvents, ServeOptions, ServeStats, Server, Transfer};
use tenfold_share::{check_store, fetch, refresh_index_entry, write_manifest, FetchOptions};
use tenfold_store::dedup::{dedup_report, DedupReport};
use tenfold_store::dict::{train_set, DictSet, TrainConfig, TrainParams};
use tenfold_store::gc::{gc, GcOptions};
use tenfold_store::io::{
    open_unbuffered, read_at, read_file_unbuffered, round_up, AlignedBuf, ALIGN,
};
use tenfold_store::order::{
    apply_order, parse_order_file, parse_trace, procmon_paths, procmon_ranges, trace_line,
};
use tenfold_store::repack::{repack_opts, verify_store_with, RepackOptions};
use tenfold_store::unreal::transform::{self, Choice};
use tenfold_store::update::{update, UpdateOptions};
use tenfold_store::{
    clear_thread_caches, scan, scan_excluding, Codec, Exclude, Order, ReadMode, RestoreOptions,
    SourceFile, Store, WriteOptions, Writer,
};

#[derive(Parser)]
#[command(version, about = "Transparent-compression research store")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pack a folder into a new store.
    Ingest {
        src: PathBuf,
        store: PathBuf,
        #[command(flatten)]
        opts: WriteArgs,
        /// Text file, one relative path per line: pack these first, in this order.
        /// Unlisted files follow in the --order order. Lines with byte ranges
        /// (path<TAB>offset<TAB>length) also put the bytes read first, in read order.
        /// See docs/trace.md.
        #[arg(long)]
        order_file: Option<PathBuf>,
        #[command(flatten)]
        hot: HotArgs,
        #[command(flatten)]
        exclude: ExcludeArgs,
        /// Write the index in slim form (no chunk hashes, compressed): much smaller, for
        /// a store that will only be read or shared. `update` refuses it.
        #[arg(long)]
        slim_index: bool,
    },
    /// Bring a store up to date with a changed source folder (for example a patched
    /// game): only new or changed data is read, chunked and stored.
    Update {
        store: PathBuf,
        src: PathBuf,
        /// Use the codec and chunk/block sizes the store was built with.
        #[command(flatten)]
        opts: WriteArgs,
    },
    /// Rewrite packs that are mostly unreferenced blocks, then verify every file.
    Gc {
        store: PathBuf,
        /// Rewrite packs whose unreferenced share of bytes is at least this (0 to 1).
        #[arg(long, default_value_t = 0.5)]
        min_garbage: f64,
    },
    /// Rewrite a store into a new one with another codec or block size, without the
    /// original files. Every file is verified by BLAKE3.
    Repack {
        src: PathBuf,
        dst: PathBuf,
        /// lz4, zstd[:level] or tfz[:level].
        #[arg(long, default_value = "tfz:6")]
        codec: Codec,
        /// Block size in KiB.
        #[arg(long, default_value_t = 16384)]
        block_kib: usize,
        /// Average chunk size in KiB.
        #[arg(long, default_value_t = 16)]
        chunk_kib: u32,
        /// Trace or order file: put the data it reads at the start of the new store,
        /// in trace order. Pass the trace a hot store was built with to keep that
        /// layout. See docs/trace.md.
        #[arg(long)]
        order_file: Option<PathBuf>,
        #[command(flatten)]
        hot: HotArgs,
        #[command(flatten)]
        exclude: ExcludeArgs,
        /// Store BCn texture mips of .uasset/.umap files as byte planes (lossless).
        /// Give it when the source store was built with --unreal (`tenfold stats`
        /// shows an "unreal" line): a repack without it writes those files plain.
        #[arg(long)]
        unreal: bool,
        /// Transform for --unreal (see `ingest --unreal-transform`).
        #[arg(long, value_enum, default_value_t = UnrealArg::Auto)]
        unreal_transform: UnrealArg,
        /// Write the new store's index in slim form (no chunk hashes, compressed): much
        /// smaller, for a store that will only be read or shared. `update` refuses it.
        #[arg(long)]
        slim_index: bool,
    },
    /// Rewrite a store's index in slim form, in place, without touching the packs: no
    /// chunk hashes or mtimes, compressed. Reads, restore, verify, the mount, fetch and
    /// gc work as before; `update` refuses the store afterwards. The old index is kept
    /// as index.prev until the new one has been read back. Refreshes manifest.json's
    /// index.bin entry when there is one.
    Slim {
        store: PathBuf,
        /// Also decode every file and check it against its BLAKE3.
        #[arg(long)]
        verify: bool,
    },
    /// Turn a Process Monitor CSV export into an order file for `ingest --order-file`.
    Trace {
        csv: PathBuf,
        /// Game folder: only files under it are kept, as paths relative to it.
        #[arg(long)]
        root: String,
        /// Emit the byte ranges read (ReadFile rows, rounded out to 64 KiB pages)
        /// instead of whole files. Needs the Detail column.
        #[arg(long)]
        ranges: bool,
        /// Write the list here instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Write every file from a store into an empty folder.
    Restore {
        store: PathBuf,
        dst: PathBuf,
        /// Continue into a non-empty folder: files already there with the right size
        /// and BLAKE3 are kept, anything else at a store path is replaced.
        #[arg(long)]
        resume: bool,
    },
    /// Decode every file of a store and check it against its BLAKE3 hash.
    Verify { store: PathBuf },
    /// Write manifest.json (every file of the store with size and BLAKE3) into the
    /// store folder, for `fetch` and `manifest --check`.
    Manifest {
        store: PathBuf,
        /// Instead, check the folder against its manifest.json: report missing,
        /// incomplete, corrupt and extra files; exit non-zero unless all listed files
        /// are present and correct.
        #[arg(long)]
        check: bool,
    },
    /// Serve one store over HTTP for `fetch`: a page with the fetch command,
    /// manifest.json and the files it lists, under a random token. For a short-lived
    /// personal transfer behind a tunnel or forwarded port; see docs/sharing.md.
    Serve {
        store: PathBuf,
        /// Address to listen on (default 127.0.0.1:8080, for a tunnel client on this
        /// machine). Only set it to listen on another interface on purpose.
        #[arg(long)]
        bind: Option<std::net::SocketAddr>,
        /// Use this token (8+ letters, digits, '-' or '_') instead of a new random one,
        /// so the URL stays the same across restarts and downloads can resume.
        #[arg(long, conflicts_with = "no_token")]
        token: Option<String>,
        /// Serve without a token: anyone who finds the address can download.
        #[arg(long)]
        no_token: bool,
        /// Public base URL to show (for example the tunnel's https:// address).
        #[arg(long)]
        public_url: Option<String>,
        /// Extra download listed on the page, as NAME=PATH (repeatable), for example
        /// --file tenfold.exe=target/release/tenfold.exe.
        #[arg(long = "file", value_name = "NAME=PATH")]
        files: Vec<String>,
        /// Connections served at once.
        #[arg(long, default_value_t = 32)]
        max_connections: usize,
        /// Keep the computer from sleeping while serving (Windows).
        #[arg(long)]
        keep_awake: bool,
        /// Upload speed limit in KiB per second, shared by all connections (0: none).
        #[arg(long, default_value_t = 0)]
        limit_kib: u64,
    },
    /// Download a store from the URL of its manifest.json into a folder, resumably:
    /// run it again after any failure to continue.
    Fetch {
        /// URL of manifest.json; the store files are fetched relative to it.
        url: String,
        dir: PathBuf,
        /// Files downloaded at once.
        #[arg(long, default_value_t = 2)]
        connections: usize,
        /// Drop and resume a connection that delivers nothing for this many seconds.
        #[arg(long, default_value_t = 60)]
        stall_secs: u64,
        /// Failed attempts in a row (without data arriving) before giving up on a file.
        #[arg(long, default_value_t = 10)]
        retries: u32,
        /// Also decode and check every file of the downloaded store.
        #[arg(long)]
        verify: bool,
        /// Download speed limit in KiB per second, shared by all connections (0: none).
        #[arg(long, default_value_t = 0)]
        limit_kib: u64,
    },
    /// Print store statistics.
    Stats {
        store: PathBuf,
        /// Also report duplicate files, chunk dedup savings and near-duplicates.
        #[arg(long)]
        dedup: bool,
        /// Rows to list in the dedup report.
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Also list where the stored bytes go, by file extension (`--top` rows).
        #[arg(long)]
        by_ext: bool,
    },
    /// Measure size and read speed against reading the original files.
    Bench {
        src: PathBuf,
        /// Where to build the temporary store (default: system temp folder).
        #[arg(long)]
        store: Option<PathBuf>,
        /// Keep the store after the benchmark.
        #[arg(long)]
        keep: bool,
        /// Write the result as JSON.
        #[arg(long)]
        json: Option<PathBuf>,
        #[command(flatten)]
        opts: WriteArgs,
    },
    /// Compare codecs on one core: ratio, encode and decode speed. Light.
    Codecs {
        file: PathBuf,
        #[command(flatten)]
        args: CodecArgs,
    },
    /// Per-file table of ratio and single-core encode/decode speed for every codec on a
    /// corpus folder (see tools/corpora.ps1), as whole-file blocks and as small blocks.
    /// Prints Markdown. One core, long (zstd:19 and tfz:9 are slow).
    CorpusBench {
        dir: PathBuf,
        /// Codecs to compare (comma-separated).
        #[arg(
            long,
            value_delimiter = ',',
            default_value = "lz4,zstd:3,zstd:9,zstd:19,tfz:3,tfz:5,tfz:7,tfz:9"
        )]
        codecs: Vec<Codec>,
        /// Largest block of the whole-file table, in MiB (a bigger file is cut into blocks).
        #[arg(long, default_value_t = 16)]
        big_mib: usize,
        /// Block size of the second table, in KiB.
        #[arg(long, default_value_t = 256)]
        small_kib: usize,
        /// Decode passes per measurement (the best one is reported).
        #[arg(long, default_value_t = 3)]
        reps: usize,
        /// Only files with these names (comma-separated).
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
    },
    /// Measure trained dictionaries on held-out data: train on half of the files (or the
    /// even blocks of one file), then compress the other half in small blocks with and
    /// without the dictionary. `path` is a folder (see --ext) or one file. Prints Markdown.
    DictBench {
        path: PathBuf,
        /// Only files with these extensions (comma-separated, no dot).
        #[arg(long, value_delimiter = ',')]
        ext: Vec<String>,
        /// Block size in KiB.
        #[arg(long, default_value_t = 64)]
        block_kib: usize,
        /// Dictionary sizes to try, in KiB (comma-separated).
        #[arg(long, value_delimiter = ',', default_value = "16,64")]
        dict_kib: Vec<usize>,
        /// Training segment length in bytes.
        #[arg(long, default_value_t = 256)]
        segment: usize,
        /// Codecs to measure: tfz levels use the tfz dictionary, zstd levels zstd's own
        /// trainer (a reference), lz4 is skipped.
        #[arg(long, value_delimiter = ',', default_value = "tfz:3,tfz:7,zstd:3")]
        codecs: Vec<Codec>,
        /// How to hold data out: `files` or `blocks` (default: files when there are
        /// at least four, else blocks).
        #[arg(long, value_enum)]
        split: Option<SplitArg>,
        /// Take every Nth matching file.
        #[arg(long, default_value_t = 1)]
        every: usize,
        /// Skip files larger than this many MiB.
        #[arg(long, default_value_t = 16)]
        max_file_mib: usize,
        /// Read at most this many MiB in total.
        #[arg(long, default_value_t = 256)]
        max_mib: usize,
        /// Decode passes per measurement (the best one is reported).
        #[arg(long, default_value_t = 3)]
        reps: usize,
    },
    /// Split UE4 packages into header / export / bulk regions and report each
    /// region's share and tfz compressibility over a sample of files. Read-only.
    UnrealProbe {
        dir: PathBuf,
        /// Extensions to include (comma-separated).
        #[arg(long, value_delimiter = ',', default_value = "uasset")]
        ext: Vec<String>,
        /// Take every Nth matching file.
        #[arg(long, default_value_t = 50)]
        every: usize,
        /// Stop after this many files.
        #[arg(long, default_value_t = 200)]
        max_files: usize,
        /// Skip files larger than this many MiB.
        #[arg(long, default_value_t = 256)]
        max_mib: u64,
        /// tfz level used for the measurement.
        #[arg(long, default_value_t = 5)]
        level: u8,
        #[arg(long, default_value_t = 4)]
        threads: usize,
    },
    /// Compare BCn planar-transform variants on the texture mips of UE4 packages.
    UnrealBcn {
        dir: PathBuf,
        #[arg(long, value_delimiter = ',', default_value = "uasset")]
        ext: Vec<String>,
        #[arg(long, default_value_t = 50)]
        every: usize,
        #[arg(long, default_value_t = 100)]
        max_files: usize,
        #[arg(long, default_value_t = 64)]
        max_mib: u64,
        #[arg(long, default_value_t = 3)]
        level: u8,
        #[arg(long, default_value_t = 4)]
        threads: usize,
    },
    /// Compare the plane transform with the BCn context model on the texture mips of a
    /// fixed list of UE4 packages (`path<TAB>size` lines, relative to ROOT). Read-only.
    UnrealBcnModel {
        root: PathBuf,
        list: PathBuf,
        /// tfz levels the stored bytes are measured at.
        #[arg(long, value_delimiter = ',', default_value = "6,10")]
        levels: Vec<u8>,
        #[arg(long, default_value_t = 4)]
        threads: usize,
        #[arg(long, default_value_t = usize::MAX)]
        max_files: usize,
    },
    /// Measurements on UE4 map packages from a fixed list (`path<TAB>size` lines,
    /// relative to ROOT). Read-only.
    UnrealUmap {
        root: PathBuf,
        list: PathBuf,
        #[arg(long, default_value_t = usize::MAX)]
        max_files: usize,
        /// What to measure: regions, captures, landscape.
        #[arg(long, default_value = "regions")]
        what: String,
        /// tfz levels (regions uses the first).
        #[arg(long, value_delimiter = ',', default_value = "6,10")]
        levels: Vec<u8>,
    },
    /// Measure hardware limits (disk, memory, codec speed) using one large file,
    /// and print the best read speed each codec could reach. Read-only.
    Gauge {
        /// A large file on the drive to measure (ideally several GB).
        file: PathBuf,
        /// Read at most this many GiB for the disk test.
        #[arg(long, default_value_t = 4)]
        max_gib: u64,
        /// Threads for disk and memory tests (default: all logical CPUs).
        #[arg(long)]
        threads: Option<usize>,
        /// Write the result as JSON.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Read a recorded trace (`path` or `path<TAB>offset<TAB>length` lines) in order
    /// from a folder: a native install or a mounted store, through the same code.
    /// Reports opens, reads, bytes, wall time and read latency. Read-only.
    Replay {
        /// Trace file (from the mount's --trace or `tenfold trace --ranges`).
        trace: PathBuf,
        /// Folder the trace paths are relative to.
        #[arg(long)]
        root: PathBuf,
        /// Bypass the OS file cache (FILE_FLAG_NO_BUFFERING, sector-aligned reads).
        #[arg(long)]
        unbuffered: bool,
        /// Worker threads taking touches in trace order (1 = serial, like a game).
        #[arg(long, default_value_t = 1)]
        threads: usize,
        /// Most files kept open at once; the least recently used is closed past it.
        #[arg(long, default_value_t = replay::DEFAULT_MAX_OPEN)]
        max_open: usize,
        /// Write the report as JSON.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Is there dedup or similarity left to take? Ingest a working set of a store's
    /// near-duplicate files plus an ordinary slice at several chunk sizes, and measure a
    /// long-window bound on near-duplicate pairs; or (--whole) count unique bytes per
    /// chunk size over a whole folder. Reads the source in place. See docs/dedup.md.
    DedupStudy(study::StudyArgs),
    /// Empty the Windows file cache and standby list so the next reads come from
    /// disk (needs an elevated terminal). See docs/measuring.md.
    DropCache,
}

#[derive(Args, Clone)]
struct CodecArgs {
    /// Start of the sample within the file, in MiB.
    #[arg(long, default_value_t = 0)]
    offset_mib: u64,
    /// Sample size in MiB.
    #[arg(long, default_value_t = 64)]
    mib: u64,
    /// Block size in KiB.
    #[arg(long, default_value_t = 256)]
    block_kib: usize,
    /// Codecs to compare (comma-separated).
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "lz4,zstd:1,zstd:3,zstd:9,tfz:1,tfz:3,tfz:5,tfz:9"
    )]
    codecs: Vec<Codec>,
}

/// Options for the hot pass (the data an `--order-file` trace reads).
#[derive(Args, Clone)]
struct HotArgs {
    /// Codec for the hot pass only (lz4, zstd[:level] or tfz[:level]); default: the
    /// store's codec. A fast one costs little space, because the hot set is small.
    #[arg(long)]
    hot_codec: Option<Codec>,
    /// Block size of the hot pass in KiB; default: the store's block size. Small
    /// blocks mean a small read decodes less.
    #[arg(long)]
    hot_block_kib: Option<usize>,
}

impl HotArgs {
    /// The hot tier to give the writer, if either option was set.
    fn tier(&self, normal: &WriteOptions) -> Option<(Codec, usize)> {
        (self.hot_codec.is_some() || self.hot_block_kib.is_some()).then(|| {
            (
                self.hot_codec.unwrap_or(normal.codec),
                self.hot_block_kib.map_or(normal.block_size, |k| k * 1024),
            )
        })
    }
}

#[derive(Args, Clone)]
struct ExcludeArgs {
    /// Leave out files whose path (relative, `/`-separated, ASCII case-insensitive)
    /// matches; repeatable. `*` and `?` match within one path component, `**` any
    /// number of components; a pattern matching a folder excludes everything in it.
    /// Example: --exclude Saved --exclude "**/*.log".
    #[arg(long, value_name = "PATTERN")]
    exclude: Vec<String>,
}

impl ExcludeArgs {
    fn parse(&self) -> Result<Exclude> {
        Exclude::new(&self.exclude)
    }
}

#[derive(Args, Clone)]
struct WriteArgs {
    /// lz4, zstd or zstd:<level>.
    #[arg(long, default_value = "zstd:3")]
    codec: Codec,
    /// Average chunk size in KiB.
    #[arg(long, default_value_t = 16)]
    chunk_kib: u32,
    /// Block size in KiB.
    #[arg(long, default_value_t = 256)]
    block_kib: usize,
    /// File packing order.
    #[arg(long, value_enum, default_value_t = OrderArg::Ext)]
    order: OrderArg,
    /// Store BCn texture mips of .uasset/.umap files as byte planes (lossless).
    #[arg(long)]
    unreal: bool,
    /// Transform for --unreal: auto (the BCn context model with tfz:10-12, byte planes
    /// otherwise), planes (undoes at memory speed) or model (texture mips about 15%
    /// smaller than planes at tfz:10, but a few MB/s per core to undo: cold stores).
    #[arg(long, value_enum, default_value_t = UnrealArg::Auto)]
    unreal_transform: UnrealArg,
    /// Train a shared dictionary of this many KiB per file extension from the source
    /// files and give it to the tfz codec (needs --codec tfz). 0 = no dictionaries.
    /// The dictionaries are stored in the store; blocks keep one only if it helps.
    #[arg(long, default_value_t = 0)]
    dict_kib: usize,
    /// Training segment length in bytes.
    #[arg(long, default_value_t = 256)]
    dict_segment: usize,
    /// Train only for these extensions (comma-separated, no dot); default: every
    /// extension with enough data.
    #[arg(long, value_delimiter = ',')]
    dict_ext: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum UnrealArg {
    Auto,
    Planes,
    Model,
}

impl UnrealArg {
    /// The writer's choice when `--unreal` is `on` and the codec is `codec`.
    fn choice(self, on: bool, codec: Codec) -> Choice {
        match (on, self) {
            (false, _) => Choice::Off,
            (true, UnrealArg::Planes) => Choice::Planes,
            (true, UnrealArg::Model) => Choice::Model,
            (true, UnrealArg::Auto) => match codec {
                Codec::Tfz(level) if level >= tenfold_store::tfz::CM_LEVEL => Choice::Model,
                _ => Choice::Planes,
            },
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum OrderArg {
    Ext,
    Path,
}

#[derive(Clone, Copy, ValueEnum)]
enum SplitArg {
    Files,
    Blocks,
}

impl WriteArgs {
    /// Train dictionaries from the source files when `--dict-kib` asks for them.
    fn train_dicts(&self, src: &Path, files: &[SourceFile]) -> Result<Option<DictSet>> {
        if self.dict_kib == 0 {
            return Ok(None);
        }
        if !matches!(self.codec, Codec::Tfz(_)) {
            bail!("--dict-kib needs --codec tfz[:level]");
        }
        let mut cfg = TrainConfig::new(
            TrainParams {
                dict_len: self.dict_kib * 1024,
                segment: self.dict_segment,
            },
            self.block_kib * 1024,
        );
        if !self.dict_ext.is_empty() {
            cfg.only = Some(
                self.dict_ext
                    .iter()
                    .map(|e| e.to_ascii_lowercase())
                    .collect(),
            );
        }
        let t = Instant::now();
        let set = train_set(src, files, &cfg)?;
        let summary: Vec<String> = set
            .iter()
            .map(|(ext, d)| format!(".{ext} {} KiB", d.len() >> 10))
            .collect();
        eprintln!(
            "trained {} dictionar{} in {:.1}s: {}",
            set.len(),
            if set.len() == 1 { "y" } else { "ies" },
            t.elapsed().as_secs_f64(),
            summary.join(", ")
        );
        Ok(Some(set))
    }
}

impl WriteArgs {
    fn unreal(&self) -> Choice {
        self.unreal_transform.choice(self.unreal, self.codec)
    }

    fn options(&self) -> WriteOptions {
        WriteOptions {
            codec: self.codec,
            chunk_avg: self.chunk_kib * 1024,
            block_size: self.block_kib * 1024,
            ..WriteOptions::default()
        }
    }

    fn order(&self) -> Order {
        match self.order {
            OrderArg::Ext => Order::Extension,
            OrderArg::Path => Order::Path,
        }
    }
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Ingest {
            src,
            store,
            opts,
            order_file,
            hot,
            exclude,
            slim_index,
        } => {
            let scanned = scan_excluding(&src, opts.order(), &exclude.parse()?)?;
            let (mut files, skipped) = (scanned.files, scanned.skipped);
            if scanned.excluded_files > 0 || !exclude.exclude.is_empty() {
                println!(
                    "excluded {} files ({})",
                    scanned.excluded_files,
                    gb(scanned.excluded_bytes)
                );
            }
            let mut touches = Vec::new();
            if let Some(path) = order_file {
                let text = fs::read_to_string(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                let listed = parse_order_file(&text);
                // A plain path list orders whole files only; ranges add a hot pass.
                let trace = parse_trace(&text);
                if trace.iter().any(|t| t.range.is_some()) {
                    touches = trace;
                }
                let (ordered, unmatched) = apply_order(files, &listed);
                files = ordered;
                println!(
                    "order file: {} paths, {unmatched} not found in {}",
                    listed.len(),
                    src.display()
                );
            }
            let dicts = opts.train_dicts(&src, &files)?;
            let t = Instant::now();
            let line = Arc::new(ProgressLine::new());
            let mut w = Writer::create(&store, opts.options())?
                .with_unreal(opts.unreal())
                .with_slim_index(slim_index)
                .with_progress(line.clone());
            if let Some(dicts) = dicts {
                w = w.with_dicts(dicts);
            }
            if let Some((codec, block_size)) = hot.tier(&opts.options()) {
                w = w.with_hot_tier(codec, block_size)?;
            }
            if !touches.is_empty() {
                w.add_hot_files(&src, &files, &touches)?;
            }
            w.add_files(&src, &files)?;
            let r = w.finish();
            line.done();
            let r = r?;
            println!(
                "{} files ({} skipped), {} -> {} ({:.2}x) in {:.1}s",
                r.files,
                r.skipped + skipped,
                gb(r.logical_bytes),
                gb(r.stored_bytes),
                ratio(r.logical_bytes, r.stored_bytes),
                t.elapsed().as_secs_f64()
            );
            if !touches.is_empty() {
                print_hot(&r);
            }
        }
        Cmd::Update { store, src, opts } => {
            let r = update(
                &store,
                &src,
                UpdateOptions {
                    write: opts.options(),
                    unreal: opts.unreal(),
                },
            )?;
            println!(
                "{} files: {} unchanged, {} modified, {} added, {} removed ({} unreadable)",
                r.files, r.unchanged, r.modified, r.added, r.removed, r.unreadable
            );
            println!(
                "re-read {}, new data {} -> {} stored in {} new blocks (+ {} index){}, {:.1}s",
                gb(r.bytes_reread),
                gb(r.new_unique_bytes),
                gb(r.new_pack_bytes),
                r.new_blocks,
                gb(r.index_bytes),
                if r.committed {
                    ""
                } else {
                    "; nothing to write"
                },
                r.seconds
            );
        }
        Cmd::Gc { store, min_garbage } => {
            let r = gc(
                &store,
                GcOptions {
                    min_garbage,
                    ..GcOptions::default()
                },
            )?;
            println!(
                "{} of {} packs rewritten, {} blocks dropped, {} -> {} ({} reclaimed), {} files verified, {:.1}s",
                r.packs_rewritten,
                r.packs,
                r.blocks_dropped,
                gb(r.bytes_before),
                gb(r.bytes_after),
                gb(r.bytes_before.saturating_sub(r.bytes_after)),
                r.files_verified,
                r.seconds
            );
        }
        Cmd::Repack {
            src,
            dst,
            codec,
            block_kib,
            chunk_kib,
            order_file,
            hot,
            exclude,
            unreal,
            unreal_transform,
            slim_index,
        } => {
            let unreal = unreal_transform.choice(unreal, codec);
            let exclude = exclude.parse()?;
            let trace = match order_file {
                Some(path) => parse_trace(
                    &fs::read_to_string(&path)
                        .with_context(|| format!("read {}", path.display()))?,
                ),
                None => Vec::new(),
            };
            let s = Store::open(&src)?;
            let opts = WriteOptions {
                codec,
                chunk_avg: chunk_kib * 1024,
                block_size: block_kib * 1024,
                ..WriteOptions::default()
            };
            let t = Instant::now();
            let line = Arc::new(ProgressLine::new());
            let tier = hot.tier(&opts);
            let rr = repack_opts(
                &s,
                &dst,
                opts,
                &RepackOptions {
                    trace: &trace,
                    hot_tier: tier,
                    exclude: exclude.clone(),
                    progress: Some(line.clone()),
                    unreal,
                    slim_index,
                },
            );
            line.done();
            let rr = rr?;
            if !exclude.is_empty() {
                println!(
                    "excluded {} files ({})",
                    rr.excluded_files,
                    gb(rr.excluded_bytes)
                );
            }
            let r = rr.ingest;
            println!(
                "{} files verified, {} -> {} ({:.2}x) in {:.1}s; source store was {}",
                r.files,
                gb(r.logical_bytes),
                gb(r.stored_bytes),
                ratio(r.logical_bytes, r.stored_bytes),
                t.elapsed().as_secs_f64(),
                gb(s.stored_bytes())
            );
            if !trace.is_empty() {
                print_hot(&r);
            }
        }
        Cmd::Slim { store, verify } => {
            let r = tenfold_store::slim::make_slim(&store, verify)?;
            if r.already_slim {
                println!("index is slim already ({})", gb(r.bytes_before));
                return Ok(());
            }
            println!(
                "index {} -> {} ({:.1}x smaller) in {:.1}s{}",
                gb(r.bytes_before),
                gb(r.bytes_after),
                r.bytes_before as f64 / r.bytes_after.max(1) as f64,
                r.seconds,
                if verify {
                    format!("; {} files verified", r.files_verified)
                } else {
                    String::new()
                }
            );
            let line = ProgressLine::new();
            let refreshed = refresh_index_entry(&store, &line);
            line.done();
            if refreshed? {
                println!("manifest.json: index.bin entry updated");
            }
        }
        Cmd::Trace {
            csv,
            root,
            ranges,
            out,
        } => {
            let text = fs::read_to_string(&csv)
                .or_else(|_| fs::read(&csv).map(|b| String::from_utf8_lossy(&b).into_owned()))
                .with_context(|| format!("read {}", csv.display()))?;
            let lines: Vec<String> = if ranges {
                procmon_ranges(&text, &root)?
                    .iter()
                    .map(|t| trace_line(&t.path, t.range.as_ref()))
                    .collect()
            } else {
                procmon_paths(&text, &root)?
            };
            let list = lines.iter().map(|p| format!("{p}\n")).collect::<String>();
            let what = if ranges { "ranges" } else { "paths" };
            match out {
                Some(path) => {
                    fs::write(&path, list)?;
                    eprintln!("{} {what} -> {}", lines.len(), path.display());
                }
                None => print!("{list}"),
            }
        }
        Cmd::Restore { store, dst, resume } => {
            let s = Store::open(&store)?;
            let t = Instant::now();
            let line = ProgressLine::new();
            let r = s.restore_with(&dst, RestoreOptions { resume }, &line);
            line.done();
            let r = r?;
            println!(
                "restored {} files ({}) in {:.1}s; {} already present and correct, {} replaced",
                r.written,
                gb(r.written_bytes),
                t.elapsed().as_secs_f64(),
                r.skipped,
                r.replaced
            );
        }
        Cmd::Verify { store } => {
            let s = Store::open(&store)?;
            let t = Instant::now();
            let line = ProgressLine::new();
            let n = verify_store_with(&s, &line);
            line.done();
            println!(
                "{} files verified ({}) in {:.1}s",
                n?,
                gb(s.index().logical_bytes()),
                t.elapsed().as_secs_f64()
            );
        }
        Cmd::Manifest { store, check } => {
            let line = ProgressLine::new();
            if check {
                let r = check_store(&store, &line);
                line.done();
                let r = r?;
                for p in &r.missing {
                    println!("missing     {p}");
                }
                for p in &r.incomplete {
                    println!("incomplete  {} ({})", p.path, p.detail);
                }
                for p in &r.corrupt {
                    println!("corrupt     {} ({})", p.path, p.detail);
                }
                for p in &r.extra {
                    println!("extra       {p} (not in the manifest; harmless)");
                }
                println!(
                    "{} of {} files ({}) present and correct; {} missing, {} incomplete, {} corrupt, {} extra",
                    r.ok,
                    r.files,
                    gb(r.bytes),
                    r.missing.len(),
                    r.incomplete.len(),
                    r.corrupt.len(),
                    r.extra.len()
                );
                if !r.is_ok() {
                    if !r.incomplete.is_empty() {
                        eprintln!("incomplete files may still be syncing: check again later");
                    }
                    bail!("the store folder does not match its manifest");
                }
                Store::open(&store)
                    .context("files match the manifest, but the store does not open")?;
                println!("store opens: ok");
            } else {
                let t = Instant::now();
                let m = write_manifest(&store, &line);
                line.done();
                let m = m?;
                println!(
                    "manifest.json: {} files, {} in {:.1}s",
                    m.total_files,
                    gb(m.total_bytes),
                    t.elapsed().as_secs_f64()
                );
            }
        }
        Cmd::Serve {
            store,
            bind,
            token,
            no_token,
            public_url,
            files,
            max_connections,
            keep_awake,
            limit_kib,
        } => serve_cmd(
            &store,
            ServeOptions {
                bind: bind.unwrap_or(ServeOptions::default().bind),
                token: match (token, no_token) {
                    (_, true) => None,
                    (Some(t), false) => Some(t),
                    (None, false) => Some(random_token()?),
                },
                public_url,
                extra_files: files
                    .iter()
                    .map(|f| {
                        let (name, path) = f
                            .split_once('=')
                            .with_context(|| format!("--file {f:?}: expected NAME=PATH"))?;
                        Ok((name.to_string(), PathBuf::from(path)))
                    })
                    .collect::<Result<_>>()?,
                max_connections,
                upload_limit: RateLimit::new(from_kib(limit_kib)),
                ..ServeOptions::default()
            },
            keep_awake,
        )?,
        Cmd::Fetch {
            url,
            dir,
            connections,
            stall_secs,
            retries,
            verify,
            limit_kib,
        } => {
            let opts = FetchOptions {
                connections,
                stall_timeout: Duration::from_secs(stall_secs.max(1)),
                retries,
                verify,
                limit: RateLimit::new(from_kib(limit_kib)),
                ..FetchOptions::default()
            };
            let t = Instant::now();
            let line = ProgressLine::new();
            let r = fetch(&url, &dir, &opts, &line);
            line.done();
            let r = r?;
            println!(
                "{} files ({}): {} downloaded, {} already complete; {} received, {} retries, {:.1}s",
                r.files,
                gb(r.bytes),
                r.downloaded,
                r.skipped,
                gb(r.received_bytes),
                r.retries,
                t.elapsed().as_secs_f64()
            );
            if verify {
                println!("{} files of the store verified", r.verified_files);
            } else {
                println!("store opens: ok (use --verify to also decode and check every file)");
            }
        }
        Cmd::Stats {
            store,
            dedup,
            top,
            by_ext,
        } => {
            let s = Store::open(&store)?;
            let idx = s.index();
            let raw = idx
                .blocks
                .iter()
                .filter(|b| b.codec == tenfold_store::codec::BlockCodec::Raw)
                .count();
            println!("files   {}", idx.files.len());
            let with = |id: u8| idx.files.iter().filter(|f| f.transform == id).count();
            let (planes, model) = (with(transform::ID), with(transform::ID_MODEL));
            if planes + model > 0 {
                println!(
                    "unreal  {} files stored with the texture transform ({planes} planes, {model} BCn model)",
                    planes + model
                );
            }
            println!("chunks  {}", idx.chunks.len());
            println!("blocks  {} ({raw} raw)", idx.blocks.len());
            println!(
                "codecs  {}",
                codec_summary(idx.blocks.iter().map(|b| b.codec))
            );
            if !idx.dicts.is_empty() {
                let with_dict = idx.blocks.iter().filter(|b| b.dict != 0).count();
                let bytes: u64 = idx.dicts.iter().map(|d| u64::from(d.len)).sum();
                println!(
                    "dicts   {} ({} KiB; {with_dict} blocks use one)",
                    idx.dicts.len(),
                    bytes >> 10
                );
            }
            println!("packs   {}", idx.packs);
            let index_bytes = fs::metadata(store.join("index.bin")).map_or(0, |m| m.len());
            println!(
                "index   {}{}",
                gb(index_bytes),
                if idx.slim {
                    " (slim: no chunk hashes; update refuses this store)"
                } else {
                    ""
                }
            );
            println!(
                "size    {} -> {} ({:.2}x)",
                gb(idx.logical_bytes()),
                gb(s.stored_bytes()),
                ratio(idx.logical_bytes(), s.stored_bytes())
            );
            if by_ext {
                print_by_ext(idx, top);
            }
            if dedup {
                print_dedup(&dedup_report(idx, top, 0.5));
            }
        }
        Cmd::Bench {
            src,
            store,
            keep,
            json,
            opts,
        } => {
            let dir = store.unwrap_or_else(|| {
                std::env::temp_dir().join(format!("tenfold-bench-{}", std::process::id()))
            });
            let result = bench(&src, &dir, &opts);
            if !keep && dir.exists() {
                fs::remove_dir_all(&dir).ok();
            }
            let result = result?;
            result.print();
            if let Some(path) = json {
                fs::write(&path, serde_json::to_string_pretty(&result)?)?;
                eprintln!("wrote {}", path.display());
            }
            if result.verify_failures > 0 {
                bail!("{} files failed verification", result.verify_failures);
            }
        }
        Cmd::Codecs { file, args } => {
            gauge::codecs(
                &file,
                args.offset_mib,
                args.mib,
                args.block_kib,
                &args.codecs,
            )?;
        }
        Cmd::CorpusBench {
            dir,
            codecs,
            big_mib,
            small_kib,
            reps,
            only,
        } => corpus::corpus_bench(&corpus::CorpusOptions {
            dir,
            codecs,
            big_block: big_mib << 20,
            small_block: small_kib << 10,
            reps,
            only,
        })?,
        Cmd::DictBench {
            path,
            ext,
            block_kib,
            dict_kib,
            segment,
            codecs,
            split,
            every,
            max_file_mib,
            max_mib,
            reps,
        } => corpus::dict_bench(&corpus::DictBenchOptions {
            path,
            ext,
            block: block_kib << 10,
            dict_kib,
            segment,
            codecs,
            split: split.map(|s| match s {
                SplitArg::Files => corpus::Split::Files,
                SplitArg::Blocks => corpus::Split::Blocks,
            }),
            every,
            max_total: max_mib << 20,
            max_file: max_file_mib << 20,
            reps,
        })?,
        Cmd::UnrealProbe {
            dir,
            ext,
            every,
            max_files,
            max_mib,
            level,
            threads,
        } => unreal_probe::run(&unreal_probe::Options {
            dir: &dir,
            exts: ext,
            every,
            max_files,
            max_mib,
            level,
            threads,
        })?,
        Cmd::UnrealBcn {
            dir,
            ext,
            every,
            max_files,
            max_mib,
            level,
            threads,
        } => unreal_probe::run_bcn(&unreal_probe::Options {
            dir: &dir,
            exts: ext,
            every,
            max_files,
            max_mib,
            level,
            threads,
        })?,
        Cmd::UnrealBcnModel {
            root,
            list,
            levels,
            threads,
            max_files,
        } => unreal_probe::run_model(&unreal_probe::ModelOptions {
            root: &root,
            list: &list,
            levels,
            threads,
            max_files,
        })?,
        Cmd::UnrealUmap {
            root,
            list,
            max_files,
            what,
            levels,
        } => {
            let o = umap_probe::Options {
                root: &root,
                list: &list,
                max_files,
                levels,
            };
            match what.as_str() {
                "regions" => umap_probe::regions(&o)?,
                "census" => umap_probe::census(&o)?,
                "captures" => umap_probe::captures(&o)?,
                "texcensus" => umap_probe::tex_census(&o)?,
                "landscape" => umap_probe::landscape(&o)?,
                other => anyhow::bail!("unknown measurement {other}"),
            }
        }
        Cmd::Gauge {
            file,
            max_gib,
            threads,
            json,
        } => {
            let threads = threads.unwrap_or_else(rayon::current_num_threads).max(1);
            let g = gauge::run(&file, max_gib, threads)?;
            g.print();
            if let Some(path) = json {
                fs::write(&path, serde_json::to_string_pretty(&g)?)?;
                eprintln!("wrote {}", path.display());
            }
        }
        Cmd::Replay {
            trace,
            root,
            unbuffered,
            threads,
            max_open,
            json,
        } => {
            let r = replay::run(&replay::Options {
                trace: &trace,
                root: &root,
                unbuffered,
                threads,
                max_open,
            })?;
            r.print();
            if let Some(path) = json {
                fs::write(&path, serde_json::to_string_pretty(&r)?)?;
                eprintln!("wrote {}", path.display());
            }
        }
        Cmd::DedupStudy(a) => study::run(&a)?,
        Cmd::DropCache => replay::drop_cache::run()?,
    }
    Ok(())
}

/// Prints one line per finished or aborted transfer and a periodic total.
struct ServeLog {
    start: Instant,
}

impl ServeEvents for ServeLog {
    fn transfer(&self, t: &Transfer) {
        let mib = t.sent as f64 / (1024.0 * 1024.0);
        println!(
            "[{:>7.0}s] {} {} bytes {}-{} sent {:.1} MiB in {:.1}s ({:.1} MiB/s){}",
            self.start.elapsed().as_secs_f64(),
            t.client,
            t.path,
            t.start,
            t.end.saturating_sub(1),
            mib,
            t.seconds,
            mib / t.seconds.max(0.001),
            if t.complete { "" } else { " ABORTED" }
        );
    }

    fn status(&self, s: &ServeStats) {
        println!(
            "[{:>7.0}s] total {} sent, {} requests, {} connections open",
            self.start.elapsed().as_secs_f64(),
            gb(s.bytes_sent),
            s.requests,
            s.connections
        );
    }
}

fn serve_cmd(store: &Path, opts: ServeOptions, keep_awake: bool) -> Result<()> {
    let tokenless = opts.token.is_none();
    let server = Server::new(store, opts)?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = stop.clone();
    ctrlc::set_handler(move || {
        // A second Ctrl+C exits at once.
        if flag.swap(true, std::sync::atomic::Ordering::Relaxed) {
            std::process::exit(130);
        }
    })
    .context("install Ctrl+C handler")?;
    let awake = keep_awake.then(KeepAwake::start);
    match &awake {
        Some(k) if k.active() => println!("keeping the computer awake while serving"),
        Some(_) => eprintln!("--keep-awake is not supported here: disable sleep yourself"),
        None => {}
    }
    let url = server.base_url()?;
    println!(
        "serving {} on http://{}",
        store.display(),
        server.local_addr()?
    );
    if tokenless {
        eprintln!("warning: no token: anyone who can reach this address can download");
    }
    println!("give your friend this command:");
    println!("  tenfold fetch {url}manifest.json <folder>");
    println!("page: {url}");
    println!("Ctrl+C to stop");
    let log = ServeLog {
        start: Instant::now(),
    };
    server.run(&stop, &log, Duration::from_secs(60))?;
    log.status(&server.stats());
    println!("stopped");
    drop(awake);
    Ok(())
}

/// Per file extension: logical bytes, bytes left after dedup and an estimate of the
/// stored bytes. A chunk counts for the first file that lists it (later uses are
/// dedup), and takes its share of its block's compressed size by length.
#[derive(Default, Clone, Copy)]
struct ExtRow {
    files: u64,
    logical: u64,
    unique: u64,
    stored: f64,
}

fn by_ext(idx: &tenfold_store::index::Index) -> Vec<(String, ExtRow)> {
    let mut rows: std::collections::HashMap<String, ExtRow> = std::collections::HashMap::new();
    let mut seen = vec![false; idx.chunks.len()];
    for f in &idx.files {
        let name = f.path.rsplit('/').next().unwrap_or(&f.path);
        let ext = name
            .rsplit_once('.')
            .map_or(String::new(), |(_, e)| e.to_ascii_lowercase());
        let row = rows.entry(ext).or_default();
        row.files += 1;
        row.logical += f.size;
        for &c in &f.chunks {
            let (Some(chunk), Some(first)) = (idx.chunks.get(c as usize), seen.get_mut(c as usize))
            else {
                continue;
            };
            if std::mem::replace(first, true) {
                continue;
            }
            row.unique += u64::from(chunk.len);
            if let Some(b) = idx.blocks.get(chunk.block as usize) {
                row.stored += f64::from(b.clen) * f64::from(chunk.len) / f64::from(b.ulen.max(1));
            }
        }
    }
    let mut rows: Vec<_> = rows.into_iter().collect();
    rows.sort_by(|a, b| {
        b.1.stored
            .total_cmp(&a.1.stored)
            .then_with(|| a.0.cmp(&b.0))
    });
    rows
}

fn print_by_ext(idx: &tenfold_store::index::Index, top: usize) {
    let rows = by_ext(idx);
    let total: f64 = rows.iter().map(|r| r.1.stored).sum();
    println!(
        "\nstored bytes by extension (estimate; a chunk counts for the first file that has it)"
    );
    println!(
        "{:<14} {:>8} {:>11} {:>11} {:>11} {:>6} {:>7} {:>7}",
        "ext", "files", "logical", "unique", "stored", "share", "codec", "total"
    );
    for (ext, r) in rows.iter().take(top) {
        println!(
            "{:<14} {:>8} {:>11} {:>11} {:>11} {:>5.1}% {:>6.2}x {:>6.2}x",
            if ext.is_empty() { "(none)" } else { ext },
            r.files,
            gb(r.logical),
            gb(r.unique),
            gb(r.stored as u64),
            100.0 * r.stored / total.max(1.0),
            r.unique as f64 / r.stored.max(1.0),
            r.logical as f64 / r.stored.max(1.0),
        );
    }
    if rows.len() > top {
        let rest: f64 = rows.iter().skip(top).map(|r| r.1.stored).sum();
        println!(
            "{} more extensions: {} stored ({:.1}%)",
            rows.len() - top,
            gb(rest as u64),
            100.0 * rest / total.max(1.0)
        );
    }
}

fn print_dedup(r: &DedupReport) {
    println!("\ndedup");
    println!(
        "whole-file duplicates  {} extra copies in {} groups, {} wasted",
        r.duplicate_files,
        r.duplicate_groups,
        gb(r.duplicate_file_bytes)
    );
    println!(
        "chunk dedup            {} of {} saved ({:.1}%), {} unique chunk bytes",
        gb(r.chunk_saved_bytes),
        gb(r.logical_bytes),
        100.0 * r.chunk_saved_bytes as f64 / r.logical_bytes.max(1) as f64,
        gb(r.unique_chunk_bytes)
    );
    println!(
        "  of which partial     {} (not whole-file duplicates)",
        gb(r.partial_saved_bytes)
    );
    if !r.top_groups.is_empty() {
        println!("top duplicated files by wasted bytes:");
        for g in &r.top_groups {
            println!(
                "  {:>10} wasted  {} copies of {}  e.g. {}",
                gb(g.wasted_bytes()),
                g.paths.len(),
                gb(g.size),
                g.paths[0]
            );
        }
    }
    println!(
        "near-duplicates (>=50% of bytes shared with one other file): {}",
        r.near_duplicate_count
    );
    for n in &r.near_duplicates {
        println!(
            "  {:>5.1}% of {}  {}  ~  {}",
            100.0 * n.share(),
            gb(n.size),
            n.path,
            n.partner
        );
    }
}

#[derive(Serialize)]
struct BenchResult {
    codec: String,
    chunk_kib: u32,
    block_kib: usize,
    order: &'static str,
    threads: usize,
    files: u64,
    skipped: u64,
    logical_bytes: u64,
    /// Sum of file sizes rounded up to 4 KiB clusters: what the files roughly occupy.
    on_disk_estimate: u64,
    unique_bytes: u64,
    stored_bytes: u64,
    blocks: u64,
    raw_blocks: u64,
    ingest_secs: f64,
    native_read_secs: [f64; 2],
    store_read_secs: [f64; 2],
    /// Unbuffered reads that bypass the OS cache: the cold-read cost.
    native_cold_secs: f64,
    store_cold_secs: f64,
    verify_failures: u64,
}

impl BenchResult {
    fn print(&self) {
        let best = |a: [f64; 2]| a[0].min(a[1]);
        let mbps = |s: f64| self.logical_bytes as f64 / 1e6 / s.max(1e-9);
        println!(
            "codec {}  chunk {} KiB  block {} KiB  order {}  threads {}",
            self.codec, self.chunk_kib, self.block_kib, self.order, self.threads
        );
        println!("files          {} ({} skipped)", self.files, self.skipped);
        println!("logical        {}", gb(self.logical_bytes));
        println!(
            "on disk (est.) {}  (4 KiB clusters)",
            gb(self.on_disk_estimate)
        );
        println!("after dedup    {}", gb(self.unique_bytes));
        println!(
            "stored         {}  ({} blocks, {} raw)",
            gb(self.stored_bytes),
            self.blocks,
            self.raw_blocks
        );
        println!(
            "SIZE           {:.2}x vs logical, {:.2}x vs on-disk",
            ratio(self.logical_bytes, self.stored_bytes),
            ratio(self.on_disk_estimate, self.stored_bytes)
        );
        println!(
            "ingest         {:.1}s  ({:.0} MB/s)",
            self.ingest_secs,
            mbps(self.ingest_secs)
        );
        println!(
            "native read    {:.2}s / {:.2}s  ({:.0} MB/s best)",
            self.native_read_secs[0],
            self.native_read_secs[1],
            mbps(best(self.native_read_secs))
        );
        println!(
            "store read     {:.2}s / {:.2}s  ({:.0} MB/s best)",
            self.store_read_secs[0],
            self.store_read_secs[1],
            mbps(best(self.store_read_secs))
        );
        println!(
            "native cold    {:.2}s  ({:.0} MB/s, unbuffered)",
            self.native_cold_secs,
            mbps(self.native_cold_secs)
        );
        println!(
            "store cold     {:.2}s  ({:.0} MB/s, unbuffered)",
            self.store_cold_secs,
            mbps(self.store_cold_secs)
        );
        println!(
            "SPEED warm     {:.2}x  (best native / best store, OS cache allowed)",
            best(self.native_read_secs) / best(self.store_read_secs).max(1e-9)
        );
        println!(
            "SPEED cold     {:.2}x  (native / store, both bypass the OS cache)",
            self.native_cold_secs / self.store_cold_secs.max(1e-9)
        );
        println!(
            "verify         {}",
            if self.verify_failures == 0 {
                "all files match BLAKE3".to_string()
            } else {
                format!("{} FAILURES", self.verify_failures)
            }
        );
    }
}

fn bench(src: &Path, dir: &Path, opts: &WriteArgs) -> Result<BenchResult> {
    let (files, scan_skipped) = scan(src, opts.order())?;
    eprintln!("scanned {} files", files.len());

    let native_cold = time(|| native_read_cold(src, &files))?;
    eprintln!("native cold read done");
    let native1 = time(|| native_read(src, &files))?;
    let native2 = time(|| native_read(src, &files))?;
    eprintln!("native warm read done");

    let dicts = opts.train_dicts(src, &files)?;
    let t = Instant::now();
    let mut w = Writer::create(dir, opts.options())
        .context("create bench store")?
        .with_unreal(opts.unreal());
    if let Some(dicts) = dicts {
        w = w.with_dicts(dicts);
    }
    w.add_files(src, &files)?;
    let report = w.finish()?;
    let ingest_secs = t.elapsed().as_secs_f64();
    eprintln!("ingest done");

    let store = Store::open(dir)?;
    let n = store.index().files.len();
    let read_all = |mode: ReadMode| -> Result<u64> {
        clear_thread_caches();
        (0..n)
            .into_par_iter()
            .map_init(Vec::new, |buf, i| -> Result<u64> {
                store.read_file_with(i, buf, mode)?;
                Ok(std::hint::black_box(buf.len()) as u64)
            })
            .sum()
    };
    let store_cold = time(|| read_all(ReadMode::Direct))?;
    eprintln!("store cold read done");
    let store1 = time(|| read_all(ReadMode::Mapped))?;
    let store2 = time(|| read_all(ReadMode::Mapped))?;
    eprintln!("store warm read done");

    let verify_failures: u64 = (0..n)
        .into_par_iter()
        .map_init(Vec::new, |buf, i| match store.verify_file(i, buf) {
            Ok(true) => 0,
            _ => 1,
        })
        .sum();

    let opts_used = opts.options();
    Ok(BenchResult {
        codec: opts_used.codec.to_string(),
        chunk_kib: opts.chunk_kib,
        block_kib: opts.block_kib,
        order: match opts.order {
            OrderArg::Ext => "ext",
            OrderArg::Path => "path",
        },
        threads: rayon::current_num_threads(),
        files: report.files,
        skipped: report.skipped + scan_skipped,
        logical_bytes: report.logical_bytes,
        on_disk_estimate: store
            .index()
            .files
            .iter()
            .map(|f| f.size.div_ceil(4096) * 4096)
            .sum(),
        unique_bytes: report.unique_bytes,
        stored_bytes: report.stored_bytes,
        blocks: report.blocks,
        raw_blocks: report.raw_blocks,
        ingest_secs,
        native_read_secs: [native1, native2],
        store_read_secs: [store1, store2],
        native_cold_secs: native_cold,
        store_cold_secs: store_cold,
        verify_failures,
    })
}

/// Files above this size are read natively as parallel parts, so the native baseline
/// gets the same intra-file parallelism the store uses. Keeps the comparison fair.
const NATIVE_PART: u64 = 8 << 20;

/// Read every source file in parallel (large files in parallel parts), through the
/// OS cache.
fn native_read(src: &Path, files: &[SourceFile]) -> Result<u64> {
    Ok(files
        .par_iter()
        .map(|f| {
            let path = src.join(&f.rel);
            if f.size <= NATIVE_PART {
                let mut buf = Vec::with_capacity(f.size as usize);
                return match File::open(&path).and_then(|mut h| h.read_to_end(&mut buf)) {
                    Ok(n) => std::hint::black_box(n) as u64,
                    Err(_) => 0,
                };
            }
            (0..f.size.div_ceil(NATIVE_PART))
                .into_par_iter()
                .map_init(
                    || vec![0u8; NATIVE_PART as usize],
                    |buf, p| {
                        let off = p * NATIVE_PART;
                        let len = NATIVE_PART.min(f.size - off) as usize;
                        File::open(&path)
                            .and_then(|h| read_fully_at(&h, off, &mut buf[..len]))
                            .map(|n| std::hint::black_box(n) as u64)
                            .unwrap_or(0)
                    },
                )
                .sum()
        })
        .sum())
}

/// Same as `native_read`, but unbuffered: bypasses the OS cache.
fn native_read_cold(src: &Path, files: &[SourceFile]) -> Result<u64> {
    Ok(files
        .par_iter()
        .map(|f| {
            let path = src.join(&f.rel);
            if f.size <= NATIVE_PART {
                let mut buf = AlignedBuf::new(f.size as usize);
                return read_file_unbuffered(&path, &mut buf)
                    .map(|n| std::hint::black_box(n) as u64)
                    .unwrap_or(0);
            }
            (0..f.size.div_ceil(NATIVE_PART))
                .into_par_iter()
                .map_init(
                    || AlignedBuf::new(NATIVE_PART as usize),
                    |buf, p| {
                        let off = p * NATIVE_PART;
                        let len = round_up(NATIVE_PART.min(f.size - off) as usize, ALIGN);
                        open_unbuffered(&path)
                            .and_then(|h| read_fully_at(&h, off, &mut buf.as_mut_slice()[..len]))
                            .map(|n| std::hint::black_box(n) as u64)
                            .unwrap_or(0)
                    },
                )
                .sum()
        })
        .sum())
}

/// Positional read until `buf` is full or the file ends.
fn read_fully_at(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        let n = read_at(file, offset + got as u64, &mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(got)
}

fn time(f: impl Fn() -> Result<u64>) -> Result<f64> {
    let t = Instant::now();
    f()?;
    Ok(t.elapsed().as_secs_f64())
}

/// Print the hot-pass part of an ingest or repack report.
fn print_hot(r: &tenfold_store::IngestReport) {
    println!(
        "hot: {} trace lines ({} paths not found), {} -> {} in the first {} blocks",
        r.hot_touches,
        r.hot_unmatched,
        gb(r.hot_bytes),
        gb(r.hot_pack_bytes),
        r.hot_blocks
    );
}

fn ratio(a: u64, b: u64) -> f64 {
    if b == 0 {
        0.0
    } else {
        a as f64 / b as f64
    }
}

fn gb(b: u64) -> String {
    if b >= 1_000_000_000 {
        format!("{:.2} GB", b as f64 / 1e9)
    } else {
        format!("{:.1} MB", b as f64 / 1e6)
    }
}

/// Blocks per codec, in block order of first use, each with the index range it spans:
/// `tfz 2700 (blocks 216..3247), lz4 200 (blocks 0..215), ...`. Shows where a hot tier
/// (`--hot-codec`) sits in the store.
fn codec_summary(codecs: impl Iterator<Item = tenfold_store::codec::BlockCodec>) -> String {
    let mut seen: Vec<(tenfold_store::codec::BlockCodec, usize, usize, usize)> = Vec::new();
    for (i, c) in codecs.enumerate() {
        match seen.iter_mut().find(|e| e.0 == c) {
            Some(e) => {
                e.1 += 1;
                e.3 = i;
            }
            None => seen.push((c, 1, i, i)),
        }
    }
    let parts: Vec<String> = seen
        .iter()
        .map(|(c, n, first, last)| {
            format!(
                "{} {n} (blocks {first}..{last})",
                format!("{c:?}").to_lowercase()
            )
        })
        .collect();
    if parts.is_empty() {
        "none".into()
    } else {
        parts.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::codec_summary;
    use tenfold_store::codec::BlockCodec::{Lz4, Raw, Tfz};

    #[test]
    fn codec_summary_counts_and_spans() {
        assert_eq!(
            codec_summary([Lz4, Raw, Lz4, Tfz, Raw, Tfz].into_iter()),
            "lz4 2 (blocks 0..2), raw 2 (blocks 1..4), tfz 2 (blocks 3..5)"
        );
        assert_eq!(codec_summary(std::iter::empty()), "none");
    }
}
