//! The WinFsp file system over a tenfold store.

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::os::windows::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use anyhow::{bail, Context, Result};
use clap::Parser;
use tenfold_mount::blocks::{Blocks, Origin};
use tenfold_mount::hot;
use tenfold_mount::oscache::{self, CacheOff, OpenStats, OsStats, Settle};
use tenfold_mount::trace::TraceLog;
use tenfold_store::order::{parse_trace, Touch};
use tenfold_store::Store;
use windows::Win32::Foundation::{
    STATUS_DIRECTORY_NOT_EMPTY, STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY,
    STATUS_INVALID_PARAMETER, STATUS_MEDIA_WRITE_PROTECTED, STATUS_NOT_A_DIRECTORY,
    STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_NOT_FOUND,
};
use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, OpenFileInfo,
    VolumeInfo, WideNameInfo,
};
use winfsp::host::{FileSystemHost, FineGuard, VolumeParams};
use winfsp::U16CStr;
use winfsp_sys::{FILE_ACCESS_RIGHTS, FILE_FLAGS_AND_ATTRIBUTES};

const ATTR_DIRECTORY: u32 = 0x10;
const ATTR_NORMAL: u32 = 0x80;
const ATTR_READONLY: u32 = 0x01;
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const CLEANUP_DELETE: u32 = 0x01;

#[derive(Parser)]
#[command(version, about = "Mount a tenfold store with WinFsp")]
struct Args {
    /// Store directory.
    store: PathBuf,
    /// Mount point: a free drive letter such as `T:`, or a directory path that does not
    /// exist yet (WinFsp creates it).
    mount: String,
    /// Writable folder: `<path inside the mount>=<real folder>`, e.g.
    /// `ShooterGame/Saved=C:\ark-saved`. Repeatable. Every operation under that path is
    /// forwarded to the real folder, and its files are opened uncached even with
    /// `--kernel-cache`, so the real files hold writes at once and changes made outside
    /// the mount show through it; the store's files stay cached.
    #[arg(long = "writable")]
    writable: Vec<String>,
    /// Extra in-memory read-only file: `<path inside the mount>=<contents>`. Repeatable.
    #[arg(long = "extra-file")]
    extra: Vec<String>,
    /// Shared decoded-block cache size in MiB.
    #[arg(long, default_value_t = 2048)]
    cache_mib: usize,
    /// Cache of decoded texture mips of files stored with the Unreal texture transform,
    /// in MiB (a read decodes only the mips it overlaps). Also the cap of the whole
    /// decoded files kept for packages whose region table cannot be built.
    #[arg(long, default_value_t = 1024)]
    file_cache_mib: usize,
    /// Print each block decode and prewarm progress (debugging).
    #[arg(long)]
    verbose: bool,
    /// Append the byte ranges served to this file, in first-read order: one
    /// `path<TAB>offset<TAB>length` line per run of new 64 KiB pages (see docs/mount.md).
    #[arg(long)]
    trace: Option<PathBuf>,
    /// Trace to prewarm from at mount: its blocks are decoded in trace order into the
    /// block cache before they are read, and reads along it stream ahead.
    #[arg(long)]
    prewarm: Option<PathBuf>,
    /// Decoded bytes prewarm may put in the block cache, in MiB. Default: half of
    /// `--cache-mib`, so the rest holds foreground reads and read-ahead without evicting
    /// what was warmed. Capped at `--cache-mib`.
    #[arg(long)]
    prewarm_mib: Option<usize>,
    /// Compressed bytes of hot blocks past the prewarm budget to page in from the packs,
    /// in MiB (0 = off).
    #[arg(long, default_value_t = 4096)]
    prefetch_mib: u64,
    /// Background decode threads (prewarm and read-ahead). Default: a quarter of the
    /// logical cores, between 2 and 4, leaving the rest to the program.
    #[arg(long)]
    bg_threads: Option<usize>,
    /// Load-order read-ahead: when a read needs hot-list block p, queue blocks p+1..=p+N
    /// (0 = off).
    #[arg(long, default_value_t = 32)]
    readahead_blocks: usize,
    /// Let the Windows cache manager cache store files (WinFsp FileInfoTimeout =
    /// infinite): repeat reads and read-ahead are served in the kernel without a round
    /// trip to this process. Always off with `--trace`, which must log the program's
    /// own reads. `--writable` files are never cached. `--kernel-cache false` turns it
    /// off.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    kernel_cache: bool,
    /// After prewarm has decoded the hot blocks within its budget, read the traced
    /// ranges through the mounted volume itself, in trace order, up to this many MiB,
    /// so they sit in the Windows cache. Needs `--prewarm` and the kernel cache.
    #[arg(long = "prewarm-os", value_name = "MIB", requires = "prewarm")]
    prewarm_os_mib: Option<u64>,
    /// Open every file of the `--prewarm` trace once through the mounted volume, on
    /// this many threads, so an on-access virus scanner checks each file before the
    /// program opens it (0 = off). Default: half the logical cores, between 2 and 8.
    #[arg(long = "open-ahead", value_name = "THREADS")]
    open_ahead: Option<usize>,
}

enum NodeKind {
    Dir(Vec<usize>),
    /// A file in the store (index into the store's file table).
    File(usize),
    /// An in-memory file.
    Extra(Arc<Vec<u8>>),
    /// The root of a writable passthrough folder.
    Pass(PathBuf),
}

struct Node {
    name: String,
    kind: NodeKind,
}

/// The directory tree of the store, plus extras and passthrough roots.
struct Tree {
    nodes: Vec<Node>,
    /// Lower-case `/`-separated relative path -> node. Root is "".
    lookup: HashMap<String, usize>,
    /// (lower-case prefix, real folder), longest first.
    passes: Vec<(String, PathBuf)>,
}

impl Tree {
    fn new() -> Self {
        let mut t = Tree {
            nodes: vec![Node {
                name: String::new(),
                kind: NodeKind::Dir(Vec::new()),
            }],
            lookup: HashMap::new(),
            passes: Vec::new(),
        };
        t.lookup.insert(String::new(), 0);
        t
    }

    /// Add `rel` with the given leaf kind, creating parent directories. An existing
    /// leaf at the same path is replaced (later additions win).
    fn add(&mut self, rel: &str, kind: NodeKind) -> Result<()> {
        let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            bail!("empty path");
        }
        let mut parent = 0usize;
        let mut key = String::new();
        for (i, part) in parts.iter().enumerate() {
            if !key.is_empty() {
                key.push('/');
            }
            key.push_str(&part.to_lowercase());
            let last = i + 1 == parts.len();
            if let Some(&id) = self.lookup.get(&key) {
                if last {
                    self.nodes[id].kind = kind;
                    return Ok(());
                }
                if !matches!(self.nodes[id].kind, NodeKind::Dir(_)) {
                    bail!("{rel}: a parent is not a directory");
                }
                parent = id;
                continue;
            }
            let id = self.nodes.len();
            self.nodes.push(Node {
                name: (*part).to_string(),
                // Replaced by the leaf kind below when this is the last component.
                kind: NodeKind::Dir(Vec::new()),
            });
            if last {
                self.nodes[id].kind = kind;
                if let NodeKind::Dir(children) = &mut self.nodes[parent].kind {
                    children.push(id);
                }
                self.lookup.insert(key, id);
                return Ok(());
            }
            if let NodeKind::Dir(children) = &mut self.nodes[parent].kind {
                children.push(id);
            }
            self.lookup.insert(key.clone(), id);
            parent = id;
        }
        Ok(())
    }
}

/// Where a path resolves to.
enum Target {
    Node(usize),
    Pass(PathBuf),
}

/// Normalise a WinFsp path (`\A\b.txt`) to the tree's lookup key (`a/b.txt`).
fn key_of(name: &U16CStr) -> String {
    name.to_string_lossy()
        .trim_start_matches('\\')
        .replace('\\', "/")
        .to_lowercase()
}

/// Blocks of the file being read to decode ahead of the read position (blocks on the
/// hot list are read ahead along the load order instead).
const READ_AHEAD_BLOCKS: usize = 3;

pub struct TenfoldFs {
    blocks: Arc<Blocks>,
    tree: Tree,
    /// FILETIME used for every store file and directory.
    time: u64,
    /// Last-use clock of the whole-file cache.
    clock: AtomicU64,
    wholes: Mutex<WholeCache>,
    /// `--trace`: the pages already logged, and the log.
    trace: Option<Mutex<TraceLog<File>>>,
}

/// A whole transformed file, decoded once and shared by every reader of it.
type WholeCell = Arc<OnceLock<Option<Arc<Vec<u8>>>>>;

/// Whole decoded transformed files with a byte cap and least-recently-used eviction.
struct WholeCache {
    /// File index -> (file, last use, bytes counted against `cap`).
    map: HashMap<usize, (WholeCell, u64, usize)>,
    bytes: usize,
    cap: usize,
}

pub enum Ctx {
    Node {
        id: usize,
        /// Start offset of each chunk of a store file, plus the file size at the end.
        starts: Option<Arc<Vec<u64>>>,
        /// The file is stored with the Unreal texture transform: reads that overlap a
        /// texture region need that region decoded (see `Blocks::read_transformed`).
        transformed: bool,
        dir: DirBuffer,
    },
    Pass {
        path: PathBuf,
        file: Option<File>,
        dir: DirBuffer,
    },
}

fn filetime_now() -> u64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64 / 100)
        .unwrap_or(0);
    unix + 116_444_736_000_000_000
}

fn fill_from_meta(meta: &fs::Metadata, info: &mut FileInfo) {
    info.file_attributes = meta.file_attributes();
    info.file_size = if meta.is_dir() { 0 } else { meta.len() };
    info.allocation_size = info.file_size.div_ceil(4096) * 4096;
    info.creation_time = meta.creation_time();
    info.last_access_time = meta.last_access_time();
    info.last_write_time = meta.last_write_time();
    info.change_time = meta.last_write_time();
    info.index_number = 0;
    info.hard_links = 0;
    info.reparse_tag = 0;
    info.ea_size = 0;
}

impl TenfoldFs {
    fn resolve(&self, key: &str) -> Option<Target> {
        for (prefix, real) in &self.tree.passes {
            if key == prefix {
                return Some(Target::Pass(real.clone()));
            }
            if let Some(rest) = key.strip_prefix(prefix.as_str()) {
                if let Some(rest) = rest.strip_prefix('/') {
                    return Some(Target::Pass(real.join(rest.replace('/', "\\"))));
                }
            }
        }
        self.tree.lookup.get(key).map(|&id| Target::Node(id))
    }

    /// Like `resolve`, but keeps the caller's spelling for new passthrough names.
    fn resolve_case_preserving(&self, name: &U16CStr) -> Option<Target> {
        let raw = name.to_string_lossy();
        let raw = raw.trim_start_matches('\\').replace('\\', "/");
        let key = raw.to_lowercase();
        for (prefix, real) in &self.tree.passes {
            if key == *prefix {
                return Some(Target::Pass(real.clone()));
            }
            if key.starts_with(prefix.as_str()) && key.as_bytes().get(prefix.len()) == Some(&b'/') {
                let rest = &raw[prefix.len() + 1..];
                return Some(Target::Pass(real.join(rest.replace('/', "\\"))));
            }
        }
        self.tree.lookup.get(&key).map(|&id| Target::Node(id))
    }

    fn node_info(&self, id: usize, info: &mut FileInfo) {
        let (attrs, size) = match &self.tree.nodes[id].kind {
            NodeKind::Dir(_) | NodeKind::Pass(_) => (ATTR_DIRECTORY, 0),
            NodeKind::File(i) => (ATTR_NORMAL, self.blocks.store().index().files[*i].size),
            NodeKind::Extra(d) => (ATTR_READONLY, d.len() as u64),
        };
        info.file_attributes = attrs;
        info.file_size = size;
        info.allocation_size = size.div_ceil(4096) * 4096;
        info.creation_time = self.time;
        info.last_access_time = self.time;
        info.last_write_time = self.time;
        info.change_time = self.time;
        info.index_number = id as u64 + 1;
        info.hard_links = 0;
        info.reparse_tag = 0;
        info.ea_size = 0;
    }

    fn chunk_starts(&self, file: usize) -> Arc<Vec<u64>> {
        Arc::new(hot::chunk_starts(self.blocks.store().index(), file))
    }

    /// Queue the next few blocks of a file, starting at chunk `from`, for decoding by
    /// the read-ahead workers. Hot-list blocks are skipped: load-order read-ahead
    /// covers them.
    fn read_ahead(&self, f: &tenfold_store::index::FileEntry, from: usize) {
        let idx = self.blocks.store().index();
        let mut ids = Vec::with_capacity(READ_AHEAD_BLOCKS);
        for &cid in f.chunks.iter().skip(from).take(256) {
            let b = idx.chunks[cid as usize].block;
            if ids.last() == Some(&b) || self.blocks.is_hot(b) {
                continue;
            }
            ids.push(b);
            if ids.len() == READ_AHEAD_BLOCKS {
                break;
            }
        }
        self.blocks.queue(&ids);
    }

    fn read_store(
        &self,
        file: usize,
        starts: &[u64],
        buf: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        let f = &self.blocks.store().index().files[file];
        if offset >= f.size {
            return Err(STATUS_END_OF_FILE.into());
        }
        let (written, next) = self
            .blocks
            .read_range(file, starts, buf, offset, Origin::Foreground)
            .map_err(|_| winfsp::FspError::from(STATUS_INVALID_PARAMETER))?;
        self.read_ahead(f, next);
        Ok(written as u32)
    }

    /// Read store file `file`: straight from its blocks; for a transformed file, with
    /// only the texture regions the read overlaps decoded, or, when its region table
    /// cannot be built, past its untouched prefix from the whole decoded file.
    fn read_file(
        &self,
        file: usize,
        starts: &[u64],
        transformed: bool,
        buffer: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        if !transformed {
            return self.read_store(file, starts, buffer, offset);
        }
        let f = &self.blocks.store().index().files[file];
        if offset >= f.size {
            return Err(STATUS_END_OF_FILE.into());
        }
        match self
            .blocks
            .read_transformed(file, starts, buffer, offset, Origin::Foreground)
        {
            Ok(Some((written, next))) => {
                self.read_ahead(f, next);
                return Ok(written as u32);
            }
            Ok(None) => {}
            Err(_) => return Err(STATUS_INVALID_PARAMETER.into()),
        }
        let end = offset.saturating_add(buffer.len() as u64).min(f.size);
        if end <= self.blocks.untouched_prefix(file, Origin::Foreground) {
            return self.read_store(file, starts, buffer, offset);
        }
        let data = self.whole_file(file)?;
        let Some(rest) = usize::try_from(offset)
            .ok()
            .and_then(|o| data.get(o..))
            .filter(|r| !r.is_empty())
        else {
            return Err(STATUS_END_OF_FILE.into());
        };
        let n = rest.len().min(buffer.len());
        buffer[..n].copy_from_slice(&rest[..n]);
        Ok(n as u32)
    }

    /// Transformed file `file`, decoded whole and untransformed. Decoded once while it
    /// stays in the cache, however many handles read it; concurrent first reads wait for
    /// one decode.
    fn whole_file(&self, file: usize) -> winfsp::Result<Arc<Vec<u8>>> {
        let tick = self.clock.fetch_add(1, Ordering::Relaxed);
        let cell = {
            let mut w = self.wholes.lock().expect("whole lock");
            let e = w
                .map
                .entry(file)
                .or_insert_with(|| (WholeCell::default(), 0, 0));
            e.1 = tick;
            e.0.clone()
        };
        let data = cell.get_or_init(|| self.blocks.decode_whole(file).ok().map(Arc::new));
        let mut w = self.wholes.lock().expect("whole lock");
        let Some(data) = data.clone() else {
            w.map.remove(&file);
            return Err(STATUS_INVALID_PARAMETER.into());
        };
        let counted = match w.map.get_mut(&file) {
            Some(e) if e.2 == 0 && Arc::ptr_eq(&e.0, &cell) => {
                e.2 = data.len();
                true
            }
            _ => false,
        };
        if counted {
            w.bytes += data.len();
            while w.bytes > w.cap {
                let Some((&old, _)) = w
                    .map
                    .iter()
                    .filter(|(k, v)| **k != file && v.2 > 0)
                    .min_by_key(|(_, v)| v.1)
                else {
                    break;
                };
                if let Some((_, _, n)) = w.map.remove(&old) {
                    w.bytes -= n;
                }
            }
        }
        Ok(data)
    }

    fn list_node_dir(&self, id: usize, dir: &DirBuffer, marker: &DirMarker) -> winfsp::Result<()> {
        let guard = dir.acquire(marker.is_none(), None)?;
        let mut info: DirInfo = DirInfo::new();
        if id != 0 {
            for dot in [".", ".."] {
                info.reset();
                info.set_name(dot)?;
                self.node_info(id, info.file_info_mut());
                guard.write(&mut info)?;
            }
        }
        if let NodeKind::Dir(children) = &self.tree.nodes[id].kind {
            for &child in children {
                info.reset();
                info.set_name(self.tree.nodes[child].name.as_str())?;
                if let NodeKind::Pass(real) = &self.tree.nodes[child].kind {
                    match fs::metadata(real) {
                        Ok(m) => fill_from_meta(&m, info.file_info_mut()),
                        Err(_) => self.node_info(child, info.file_info_mut()),
                    }
                } else {
                    self.node_info(child, info.file_info_mut());
                }
                guard.write(&mut info)?;
            }
        }
        Ok(())
    }

    fn list_pass_dir(
        &self,
        path: &Path,
        dir: &DirBuffer,
        marker: &DirMarker,
        is_root: bool,
    ) -> winfsp::Result<()> {
        let guard = dir.acquire(marker.is_none(), None)?;
        let mut info: DirInfo = DirInfo::new();
        let meta = fs::metadata(path)?;
        if !is_root || path.parent().is_some() {
            for dot in [".", ".."] {
                info.reset();
                info.set_name(dot)?;
                fill_from_meta(&meta, info.file_info_mut());
                guard.write(&mut info)?;
            }
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let Ok(m) = entry.metadata() else { continue };
            info.reset();
            info.set_name(entry.file_name().to_string_lossy().as_ref())?;
            fill_from_meta(&m, info.file_info_mut());
            guard.write(&mut info)?;
        }
        Ok(())
    }
}

fn write_protected<T>() -> winfsp::Result<T> {
    Err(STATUS_MEDIA_WRITE_PROTECTED.into())
}

impl FileSystemContext for TenfoldFs {
    type FileContext = Ctx;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        _security_descriptor: Option<&mut [c_void]>,
        _resolve: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> winfsp::Result<FileSecurity> {
        let attributes = match self.resolve(&key_of(file_name)) {
            Some(Target::Node(id)) => {
                let mut info = FileInfo::default();
                self.node_info(id, &mut info);
                info.file_attributes
            }
            Some(Target::Pass(path)) => fs::metadata(&path)
                .map_err(|_| winfsp::FspError::from(STATUS_OBJECT_NAME_NOT_FOUND))?
                .file_attributes(),
            None => return Err(STATUS_OBJECT_NAME_NOT_FOUND.into()),
        };
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: 0,
            attributes,
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: FILE_ACCESS_RIGHTS,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Ctx> {
        match self.resolve(&key_of(file_name)) {
            Some(Target::Node(id)) => {
                let is_dir = matches!(self.tree.nodes[id].kind, NodeKind::Dir(_));
                if is_dir && create_options & FILE_NON_DIRECTORY_FILE != 0 {
                    return Err(STATUS_FILE_IS_A_DIRECTORY.into());
                }
                if !is_dir && create_options & FILE_DIRECTORY_FILE != 0 {
                    return Err(STATUS_NOT_A_DIRECTORY.into());
                }
                self.node_info(id, file_info.as_mut());
                let starts = match &self.tree.nodes[id].kind {
                    NodeKind::File(i) => Some(self.chunk_starts(*i)),
                    _ => None,
                };
                // Nothing is decoded on open: programs open files just to query them,
                // and most reads of a transformed package hit its untouched header.
                let transformed = matches!(
                    &self.tree.nodes[id].kind,
                    NodeKind::File(i) if self.blocks.store().index().files[*i].transform != 0
                );
                Ok(Ctx::Node {
                    id,
                    starts,
                    transformed,
                    dir: DirBuffer::new(),
                })
            }
            Some(Target::Pass(path)) => {
                let meta = fs::metadata(&path)
                    .map_err(|_| winfsp::FspError::from(STATUS_OBJECT_NAME_NOT_FOUND))?;
                uncached_open();
                if meta.is_dir() && create_options & FILE_NON_DIRECTORY_FILE != 0 {
                    return Err(STATUS_FILE_IS_A_DIRECTORY.into());
                }
                if !meta.is_dir() && create_options & FILE_DIRECTORY_FILE != 0 {
                    return Err(STATUS_NOT_A_DIRECTORY.into());
                }
                fill_from_meta(&meta, file_info.as_mut());
                let file = if meta.is_dir() {
                    None
                } else {
                    Some(
                        OpenOptions::new()
                            .read(true)
                            .write(true)
                            .open(&path)
                            .or_else(|_| File::open(&path))?,
                    )
                };
                Ok(Ctx::Pass {
                    path,
                    file,
                    dir: DirBuffer::new(),
                })
            }
            None => Err(STATUS_OBJECT_NAME_NOT_FOUND.into()),
        }
    }

    fn close(&self, _context: Ctx) {}

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: FILE_ACCESS_RIGHTS,
        _file_attributes: FILE_FLAGS_AND_ATTRIBUTES,
        _security_descriptor: Option<&[c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> winfsp::Result<Ctx> {
        let Some(Target::Pass(path)) = self.resolve_case_preserving(file_name) else {
            return match self.resolve(&key_of(file_name)) {
                Some(_) => Err(STATUS_OBJECT_NAME_COLLISION.into()),
                None => write_protected(),
            };
        };
        uncached_open();
        let file = if create_options & FILE_DIRECTORY_FILE != 0 {
            fs::create_dir(&path).map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    winfsp::FspError::from(STATUS_OBJECT_NAME_COLLISION)
                } else {
                    e.into()
                }
            })?;
            None
        } else {
            Some(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|e| {
                        if e.kind() == std::io::ErrorKind::AlreadyExists {
                            winfsp::FspError::from(STATUS_OBJECT_NAME_COLLISION)
                        } else {
                            e.into()
                        }
                    })?,
            )
        };
        fill_from_meta(&fs::metadata(&path)?, file_info.as_mut());
        Ok(Ctx::Pass {
            path,
            file,
            dir: DirBuffer::new(),
        })
    }

    fn cleanup(&self, context: &Ctx, _file_name: Option<&U16CStr>, flags: u32) {
        if flags & CLEANUP_DELETE == 0 {
            return;
        }
        if let Ctx::Pass { path, file, .. } = context {
            let _ = if file.is_some() {
                fs::remove_file(path)
            } else {
                fs::remove_dir(path)
            };
        }
    }

    fn flush(&self, context: Option<&Ctx>, file_info: &mut FileInfo) -> winfsp::Result<()> {
        if let Some(Ctx::Pass { path, file, .. }) = context {
            if let Some(f) = file {
                f.sync_all()?;
            }
            fill_from_meta(&fs::metadata(path)?, file_info);
        }
        Ok(())
    }

    fn get_file_info(&self, context: &Ctx, file_info: &mut FileInfo) -> winfsp::Result<()> {
        match context {
            Ctx::Node { id, .. } => self.node_info(*id, file_info),
            Ctx::Pass { path, .. } => fill_from_meta(&fs::metadata(path)?, file_info),
        }
        Ok(())
    }

    fn overwrite(
        &self,
        context: &Ctx,
        _file_attributes: FILE_FLAGS_AND_ATTRIBUTES,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        match context {
            Ctx::Pass {
                path,
                file: Some(f),
                ..
            } => {
                f.set_len(0)?;
                fill_from_meta(&fs::metadata(path)?, file_info);
                Ok(())
            }
            _ => write_protected(),
        }
    }

    fn read_directory(
        &self,
        context: &Ctx,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> winfsp::Result<u32> {
        match context {
            Ctx::Node { id, dir, .. } => {
                self.list_node_dir(*id, dir, &marker)?;
                Ok(dir.read(marker, buffer))
            }
            Ctx::Pass {
                path,
                dir,
                file: None,
            } => {
                self.list_pass_dir(path, dir, &marker, false)?;
                Ok(dir.read(marker, buffer))
            }
            Ctx::Pass { .. } => Err(STATUS_NOT_A_DIRECTORY.into()),
        }
    }

    fn rename(
        &self,
        _context: &Ctx,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> winfsp::Result<()> {
        let (Some(Target::Pass(from)), Some(Target::Pass(to))) = (
            self.resolve_case_preserving(file_name),
            self.resolve_case_preserving(new_file_name),
        ) else {
            return write_protected();
        };
        if to.exists() && !replace_if_exists {
            return Err(STATUS_OBJECT_NAME_COLLISION.into());
        }
        fs::rename(from, to)?;
        Ok(())
    }

    fn set_basic_info(
        &self,
        context: &Ctx,
        _file_attributes: u32,
        _creation_time: u64,
        _last_access_time: u64,
        _last_write_time: u64,
        _last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        // Times and attributes are not persisted; report the current state.
        self.get_file_info(context, file_info)
    }

    fn set_delete(
        &self,
        context: &Ctx,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> winfsp::Result<()> {
        match context {
            Ctx::Pass {
                path, file: None, ..
            } if delete_file => {
                if fs::read_dir(path)?.next().is_some() {
                    return Err(STATUS_DIRECTORY_NOT_EMPTY.into());
                }
                Ok(())
            }
            Ctx::Pass { .. } => Ok(()),
            Ctx::Node { .. } => write_protected(),
        }
    }

    fn set_file_size(
        &self,
        context: &Ctx,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<()> {
        match context {
            Ctx::Pass {
                path,
                file: Some(f),
                ..
            } => {
                let len = f.metadata()?.len();
                if !set_allocation_size || new_size < len {
                    f.set_len(new_size)?;
                }
                fill_from_meta(&fs::metadata(path)?, file_info);
                Ok(())
            }
            _ => write_protected(),
        }
    }

    fn read(&self, context: &Ctx, buffer: &mut [u8], offset: u64) -> winfsp::Result<u32> {
        match context {
            Ctx::Node {
                id,
                starts,
                transformed,
                ..
            } => match (&self.tree.nodes[*id].kind, starts) {
                (NodeKind::File(i), Some(s)) => {
                    let f = &self.blocks.store().index().files[*i];
                    if let Some(t) = &self.trace {
                        // The caller's offsets, also for transformed files. Lines are
                        // flushed as written, so the log survives a killed process.
                        let mut t = t.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = t.record(*i, &f.path, f.size, offset, buffer.len() as u64);
                    }
                    let n = self.read_file(*i, s, *transformed, buffer, offset)?;
                    let stats = self.blocks.stats();
                    stats.reads.fetch_add(1, Ordering::Relaxed);
                    stats.read_bytes.fetch_add(u64::from(n), Ordering::Relaxed);
                    Ok(n)
                }
                (NodeKind::Extra(data), _) => {
                    let Some(rest) = data.get(offset as usize..).filter(|r| !r.is_empty()) else {
                        return Err(STATUS_END_OF_FILE.into());
                    };
                    let n = rest.len().min(buffer.len());
                    buffer[..n].copy_from_slice(&rest[..n]);
                    Ok(n as u32)
                }
                _ => Err(STATUS_FILE_IS_A_DIRECTORY.into()),
            },
            Ctx::Pass { file: Some(f), .. } => {
                let n = f.seek_read(buffer, offset)?;
                if n == 0 && !buffer.is_empty() {
                    return Err(STATUS_END_OF_FILE.into());
                }
                Ok(n as u32)
            }
            Ctx::Pass { .. } => Err(STATUS_FILE_IS_A_DIRECTORY.into()),
        }
    }

    fn write(
        &self,
        context: &Ctx,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> winfsp::Result<u32> {
        let Ctx::Pass {
            path,
            file: Some(f),
            ..
        } = context
        else {
            return write_protected();
        };
        let len = f.metadata()?.len();
        let offset = if write_to_eof { len } else { offset };
        let mut data = buffer;
        if constrained_io {
            if offset >= len {
                fill_from_meta(&fs::metadata(path)?, file_info);
                return Ok(0);
            }
            data = &buffer[..buffer.len().min((len - offset) as usize)];
        }
        let mut done = 0;
        while done < data.len() {
            done += f.seek_write(&data[done..], offset + done as u64)?;
        }
        fill_from_meta(&fs::metadata(path)?, file_info);
        Ok(done as u32)
    }

    fn get_volume_info(&self, out: &mut VolumeInfo) -> winfsp::Result<()> {
        out.total_size = self.blocks.store().index().logical_bytes();
        out.free_size = 0;
        out.set_volume_label("tenfold");
        Ok(())
    }
}

pub fn run() -> Result<()> {
    let args = Args::parse();
    add_winfsp_dll_dir();
    let _init = winfsp::winfsp_init().context(
        "WinFsp is not installed (winfsp-x64.dll not found); install it from winfsp.dev",
    )?;

    eprintln!("opening store {}", args.store.display());
    let store = Store::open(&args.store)?;
    let mut tree = Tree::new();
    for (i, f) in store.index().files.iter().enumerate() {
        tree.add(&f.path, NodeKind::File(i))?;
    }
    for spec in &args.extra {
        let (rel, contents) = spec
            .split_once('=')
            .context("--extra-file must be <path>=<contents>")?;
        tree.add(
            &rel.replace('\\', "/"),
            NodeKind::Extra(Arc::new(contents.as_bytes().to_vec())),
        )?;
    }
    for spec in &args.writable {
        let (rel, real) = spec
            .split_once('=')
            .context("--writable must be <path inside mount>=<real folder>")?;
        let rel = rel.replace('\\', "/").trim_matches('/').to_string();
        let real = PathBuf::from(real);
        fs::create_dir_all(&real).with_context(|| format!("create {}", real.display()))?;
        tree.add(&rel, NodeKind::Pass(real.clone()))?;
        tree.passes.push((rel.to_lowercase(), real));
    }
    tree.passes.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));

    let files = store.index().files.len();
    let logical = store.index().logical_bytes();
    let stored = store.stored_bytes();
    let cache_bytes = args.cache_mib << 20;
    let blocks = Arc::new(
        Blocks::new(store, cache_bytes, args.readahead_blocks, args.verbose)
            .with_region_cache(args.file_cache_mib << 20),
    );
    let bg_threads = args.bg_threads.unwrap_or_else(default_bg_threads).max(1);
    blocks.spawn_workers(bg_threads)?;
    if let Some(path) = &args.prewarm {
        let budget = args
            .prewarm_mib
            .map_or(cache_bytes / 2, |m| m << 20)
            .min(cache_bytes) as u64;
        spawn_prewarm(
            blocks.clone(),
            path.clone(),
            budget,
            args.prefetch_mib << 20,
            bg_threads,
            args.verbose,
        )?;
    }
    let fsys = TenfoldFs {
        tree,
        blocks: blocks.clone(),
        time: filetime_now(),
        clock: AtomicU64::new(0),
        wholes: Mutex::new(WholeCache {
            map: HashMap::new(),
            bytes: 0,
            cap: args.file_cache_mib << 20,
        }),
        trace: match &args.trace {
            Some(p) => Some(Mutex::new(TraceLog::new(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .with_context(|| format!("open trace {}", p.display()))?,
            ))),
            None => None,
        },
    };

    let cache = oscache::kernel_cache(args.kernel_cache, args.trace.is_some());
    let mut params = VolumeParams::new();
    params
        .sector_size(4096)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .case_sensitive_search(false)
        .case_preserved_names(true)
        .unicode_on_disk(true)
        .persistent_acls(false)
        .post_cleanup_when_modified_only(true)
        .file_info_timeout(oscache::file_info_timeout(cache))
        .filesystem_name("tenfold");
    match cache {
        Ok(()) => eprintln!("kernel cache: on (Windows caches file data and info)"),
        Err(CacheOff::Trace) => {
            eprintln!("kernel cache: off (--trace logs the program's own reads)")
        }
        Err(CacheOff::Requested) => eprintln!("kernel cache: off"),
    }
    let mut host = FileSystemHost::<TenfoldFs, FineGuard>::new(params, fsys)
        .context("create WinFsp file system")?;
    host.mount(args.mount.as_str()).context("mount")?;
    host.start().context("start WinFsp dispatcher")?;
    eprintln!(
        "mounted {} at {}: {} files, {:.2} GB logical in {:.2} GB stored ({:.2}x). Press Ctrl+C to unmount.",
        args.store.display(),
        args.mount,
        files,
        logical as f64 / 1e9,
        stored as f64 / 1e9,
        logical as f64 / stored.max(1) as f64
    );

    let mounted = Instant::now();

    // Started only now that the dispatcher runs: their opens and reads go through the
    // volume. Each runs on its own threads and is joined before the dispatcher stops.
    let stop = Arc::new(AtomicBool::new(false));
    let os_stats = Arc::new(OsStats::default());
    let open_stats = Arc::new(OpenStats::default());
    let mut threads = Vec::new();
    let mut os_ran = false;
    let mut open_ran = false;
    let mut settle = None;
    if let Some(trace) = &args.prewarm {
        let os_mib = match args.prewarm_os_mib {
            Some(_) if cache.is_err() => {
                eprintln!("prewarm-os: skipped, the kernel cache is off");
                0
            }
            m => m.unwrap_or(0),
        };
        let open_threads = match args.open_ahead.unwrap_or_else(default_open_threads) {
            n if n > 0 && args.trace.is_some() => {
                eprintln!("open-ahead: skipped, --trace logs the program's own opens");
                0
            }
            n => n,
        };
        let phases = 1 + usize::from(os_mib > 0) + usize::from(open_threads > 0);
        let st = Arc::new(Settle::new(mounted, phases));
        threads.push(spawn_prewarm_watch(
            blocks.clone(),
            stop.clone(),
            st.clone(),
        )?);
        if open_threads > 0 {
            open_ran = true;
            threads.push(spawn_open_ahead(
                blocks.clone(),
                trace.clone(),
                args.mount.clone(),
                open_threads,
                stop.clone(),
                open_stats.clone(),
                st.clone(),
            )?);
        }
        if os_mib > 0 {
            os_ran = true;
            threads.push(spawn_prewarm_os(
                blocks.clone(),
                trace.clone(),
                args.mount.clone(),
                os_mib << 20,
                stop.clone(),
                os_stats.clone(),
                st.clone(),
            )?);
        }
        settle = Some(st);
    }

    let (tx, rx) = std::sync::mpsc::channel();
    ctrlc_channel(tx)?;
    let _ = rx.recv();
    eprintln!("unmounting");
    // Stop and join the background openers and readers while the dispatcher still
    // serves the requests they have in flight.
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        let _ = t.join();
    }
    host.stop();
    host.unmount();
    blocks.stop();
    eprintln!("{}", blocks.stats().report());
    if open_ran {
        eprintln!("{}", open_stats.report());
    }
    if os_ran {
        eprintln!("{}", os_stats.report());
    }
    if let Some(st) = settle {
        match st.settled() {
            Some(d) => eprintln!("settled: {:.2} s after mount", d.as_secs_f64()),
            None => eprintln!("settled: no (unmounted before prewarm finished)"),
        }
    }
    Ok(())
}

/// Mark a background phase finished; the last one prints the settled line.
fn finish_phase(settle: &Settle) {
    if let Some(d) = settle.finish() {
        eprintln!(
            "settled: {:.2} s after mount; prewarm is done, starting the program now gets its full benefit",
            d.as_secs_f64()
        );
    }
}

/// Wait for the block prewarm to finish (or for its trace to fail), then finish its
/// settle phase. Polls; never touches the volume.
fn spawn_prewarm_watch(
    blocks: Arc<Blocks>,
    stop: Arc<AtomicBool>,
    settle: Arc<Settle>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("tenfold-prewarm-watch".into())
        .spawn(move || {
            if wait_prewarm(&blocks, &stop) {
                finish_phase(&settle);
            }
        })
        .context("spawn prewarm watch thread")
}

/// Wait until the block prewarm has decoded its budgeted blocks, or the prewarm thread
/// gave up on its trace. False if `stop` came first.
fn wait_prewarm(blocks: &Blocks, stop: &AtomicBool) -> bool {
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let st = blocks.stats();
        if st.prewarm_ms.load(Ordering::Relaxed) != u64::MAX
            || PREWARM_GAVE_UP.load(Ordering::Relaxed)
        {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Set when the prewarm thread could not use its trace: nothing will be prewarmed.
static PREWARM_GAVE_UP: AtomicBool = AtomicBool::new(false);

/// `--prewarm-os` reads on one thread, in trace order: more threads did not finish
/// sooner, and a program started before they finish needs the earliest data first.
const OS_READ_THREADS: usize = 1;

/// Half the logical cores, between 2 and 8: the opens mostly wait on the scanner, and
/// the program usually starts after the mount has settled.
fn default_open_threads() -> usize {
    std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(2, 8))
}

/// Open-ahead: open each file of the trace once through the mounted volume (`root`) on
/// `threads` threads of its own (never a dispatcher thread, no mount lock held), so the
/// on-access scanner's first-open check is paid now, in parallel. Checks `stop` between
/// files; join it before stopping the dispatcher.
fn spawn_open_ahead(
    blocks: Arc<Blocks>,
    trace: PathBuf,
    root: String,
    threads: usize,
    stop: Arc<AtomicBool>,
    stats: Arc<OpenStats>,
    settle: Arc<Settle>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("tenfold-open-ahead".into())
        .spawn(move || {
            let files = match read_trace(&trace, "open-ahead") {
                Some(touches) => {
                    let paths = hot::path_map(blocks.store().index());
                    oscache::open_list(&touches, |p| paths.contains_key(&hot::path_key(p)))
                }
                None => Vec::new(),
            };
            // Alongside the block prewarm, not after it: the scanner's reads decode the
            // blocks they need either way, and waiting for prewarm settled later.
            let root = root.trim_end_matches(['\\', '/']).to_string();
            oscache::open_ahead(&files, threads, &stop, &stats, |path| {
                File::open(format!("{root}\\{}", path.replace('/', "\\"))).map(drop)
            });
            if stats.done.load(Ordering::Relaxed) {
                eprintln!("{}", stats.report());
                finish_phase(&settle);
            }
        })
        .context("spawn open-ahead thread")
}

/// Mark the open being answered as uncached (`Rsp.Create.Opened.DisableCache`): Windows
/// then sends every read and write of it to the mount, so a passthrough file always
/// shows the real file, while the store's files keep the kernel cache. Must run inside an
/// Open/Create callback, on the WinFsp dispatcher thread that owns the response.
fn uncached_open() {
    // SAFETY: the dispatcher sets this thread-local context to its own request and
    // response buffers before calling a handler (WinFsp `FspFileSystemDispatcherThread`)
    // and zeroes the response per request; within a Create-kind handler `Rsp.Create.Opened`
    // is the active union member, and only this flag bit is written.
    unsafe {
        let ctx = winfsp_sys::FspFileSystemGetOperationContext();
        if let Some(rsp) = ctx.as_ref().and_then(|c| c.Response.as_mut()) {
            rsp.Rsp.Create.Opened.set_DisableCache(1);
        }
    }
}

/// A quarter of the logical cores, between 2 and 4: the mounted program keeps the rest.
fn default_bg_threads() -> usize {
    std::thread::available_parallelism().map_or(2, |n| (n.get() / 4).clamp(2, 4))
}

/// Largest `--prewarm` trace read (a hostile or runaway file is refused, not loaded).
const MAX_TRACE_BYTES: u64 = 256 << 20;

/// Read and parse a `--prewarm` trace; a missing, unreadable or oversized file is
/// reported (prefixed with `who`) and gives None.
fn read_trace(path: &Path, who: &str) -> Option<Vec<Touch>> {
    match fs::metadata(path) {
        Ok(m) if m.len() > MAX_TRACE_BYTES => {
            eprintln!(
                "{who}: {} is over {} MiB, ignored",
                path.display(),
                MAX_TRACE_BYTES >> 20
            );
            None
        }
        Ok(_) => match fs::read(path) {
            Ok(b) => Some(parse_trace(&String::from_utf8_lossy(&b))),
            Err(e) => {
                eprintln!("{who}: read {}: {e}", path.display());
                None
            }
        },
        Err(e) => {
            eprintln!("{who}: {}: {e}", path.display());
            None
        }
    }
}

/// `--prewarm-os`: once prewarm has decoded its budgeted blocks, read the trace's
/// ranges through the mounted volume (`root`), so the Windows cache holds them. Runs
/// on its own thread, never a WinFsp dispatcher thread, and holds none of the mount's
/// locks while it reads, so the dispatcher serves these reads like any other
/// program's. Checks `stop` between reads; join it before stopping the dispatcher.
fn spawn_prewarm_os(
    blocks: Arc<Blocks>,
    trace: PathBuf,
    root: String,
    budget: u64,
    stop: Arc<AtomicBool>,
    stats: Arc<OsStats>,
    settle: Arc<Settle>,
) -> Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("tenfold-prewarm-os".into())
        .spawn(move || {
            let touches = read_trace(&trace, "prewarm-os").unwrap_or_default();
            // Wait for the block prewarm (its budgeted blocks decoded), so these reads
            // copy from the block cache instead of decoding on dispatcher threads.
            if !wait_prewarm(&blocks, &stop) {
                return;
            }
            let idx = blocks.store().index();
            let paths = hot::path_map(idx);
            let plan = oscache::plan(
                &touches,
                |p| paths.get(&hot::path_key(p)).map(|&i| idx.files[i].size),
                budget,
            );
            let root = root.trim_end_matches(['\\', '/']).to_string();
            let init = || None::<(String, File)>;
            oscache::run(
                &plan,
                OS_READ_THREADS,
                &stop,
                &stats,
                init,
                |open, path, offset, buf| {
                    if open.as_ref().map(|(p, _)| p.as_str()) != Some(path) {
                        *open = None; // close the previous file before opening the next
                        let full = format!("{root}\\{}", path.replace('/', "\\"));
                        *open = Some((path.to_string(), File::open(full)?));
                    }
                    let (_, f) = open.as_ref().expect("opened above");
                    let mut done = 0;
                    while done < buf.len() {
                        let n = f.seek_read(&mut buf[done..], offset + done as u64)?;
                        if n == 0 {
                            return Err(std::io::ErrorKind::UnexpectedEof.into());
                        }
                        done += n;
                    }
                    Ok(())
                },
            );
            if stats.done.load(Ordering::Relaxed) {
                eprintln!("{}", stats.report());
                finish_phase(&settle);
            }
        })
        .context("spawn prewarm-os thread")
}

/// In the background: read the trace, resolve it to the hot list, start prewarm on the
/// workers, then page in the compressed bytes of hot blocks. Mounting does not wait.
/// A bad trace is reported and the mount carries on without prewarm.
fn spawn_prewarm(
    blocks: Arc<Blocks>,
    path: PathBuf,
    budget: u64,
    prefetch: u64,
    threads: usize,
    verbose: bool,
) -> Result<()> {
    std::thread::Builder::new()
        .name("tenfold-prewarm".into())
        .spawn(move || {
            let t0 = Instant::now();
            let Some(touches) = read_trace(&path, "prewarm") else {
                PREWARM_GAVE_UP.store(true, Ordering::Relaxed);
                return;
            };
            let hot = blocks.resolve_hot(&touches, threads);
            eprintln!(
                "prewarm: {} trace lines -> {} hot blocks in {:.2} s ({} unmatched, {} empty, {} whole transformed files); budget {} MiB",
                touches.len(),
                hot.len(),
                t0.elapsed().as_secs_f64(),
                hot.unmatched,
                hot.empty,
                hot.whole_files,
                budget >> 20
            );
            blocks.start_prewarm(hot, budget);
            if prefetch > 0 {
                blocks.touch_hot(prefetch);
            }
            if verbose {
                eprintln!("{}", blocks.stats().report());
            }
        })
        .context("spawn prewarm thread")?;
    Ok(())
}

/// Wait for Ctrl+C without an extra dependency: a console control handler.
fn ctrlc_channel(tx: std::sync::mpsc::Sender<()>) -> Result<()> {
    use std::sync::OnceLock;
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    static TX: OnceLock<Mutex<std::sync::mpsc::Sender<()>>> = OnceLock::new();
    let _ = TX.set(Mutex::new(tx));
    unsafe extern "system" fn handler(_ctrl: u32) -> windows::core::BOOL {
        if let Some(tx) = TX.get() {
            let _ = tx.lock().map(|t| t.send(()));
        }
        true.into()
    }
    // SAFETY: registers a plain function with no captured state; the handler only
    // touches a process-wide OnceLock.
    unsafe { SetConsoleCtrlHandler(Some(handler), true)? };
    Ok(())
}

/// Let the loader find an installed WinFsp: `TENFOLD_WINFSP_BIN`, else the default
/// install folder. A `winfsp-x64.dll` next to the executable still wins.
fn add_winfsp_dll_dir() {
    use windows::core::HSTRING;
    use windows::Win32::System::LibraryLoader::SetDllDirectoryW;
    let dir = std::env::var("TENFOLD_WINFSP_BIN")
        .unwrap_or_else(|_| r"C:\Program Files (x86)\WinFsp\bin".to_string());
    if Path::new(&dir).join("winfsp-x64.dll").exists() {
        // SAFETY: passes a valid, NUL-terminated wide string that outlives the call.
        let _ = unsafe { SetDllDirectoryW(&HSTRING::from(dir.as_str())) };
    }
}
