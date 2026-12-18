//! The WinFsp file system over a tenfold store.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::windows::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};

use anyhow::{bail, Context, Result};
use clap::Parser;
use tenfold_store::{unreal, Store};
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
    /// `ShooterGame/Saved=C:\ark-saved`. Repeatable. Reads and writes under that path
    /// go to the real folder.
    #[arg(long = "writable")]
    writable: Vec<String>,
    /// Extra in-memory read-only file: `<path inside the mount>=<contents>`. Repeatable.
    #[arg(long = "extra-file")]
    extra: Vec<String>,
    /// Shared decoded-block cache size in MiB.
    #[arg(long, default_value_t = 2048)]
    cache_mib: usize,
    /// Cache of whole decoded files stored with the Unreal texture transform, in MiB.
    /// Only reads past a package's header and exports need them.
    #[arg(long, default_value_t = 1024)]
    file_cache_mib: usize,
    /// Print each block decode (debugging).
    #[arg(long)]
    verbose: bool,
    /// Append each store file's path to this file the first time it is read: a load
    /// order for `tenfold ingest --order-file` (see docs/trace.md).
    #[arg(long)]
    trace: Option<PathBuf>,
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

/// Shared cache of decoded blocks with a byte cap and least-recently-used eviction.
struct BlockCache {
    map: HashMap<u32, (Arc<Vec<u8>>, u64)>,
    bytes: usize,
    cap: usize,
}

/// The store plus its shared decoded-block cache; shared with read-ahead workers.
struct Blocks {
    store: Store,
    cache: Mutex<BlockCache>,
    clock: AtomicU64,
    /// Blocks queued for or being decoded by read-ahead workers.
    inflight: Mutex<HashSet<u32>>,
    /// Signalled whenever a claimed decode finishes.
    done: Condvar,
    verbose: bool,
}

/// Blocks to decode ahead of the current read position.
const READ_AHEAD_BLOCKS: usize = 3;
const READ_AHEAD_WORKERS: usize = 4;

pub struct TenfoldFs {
    blocks: Arc<Blocks>,
    tree: Tree,
    /// FILETIME used for every store file and directory.
    time: u64,
    prefetch: Mutex<mpsc::Sender<u32>>,
    /// Per transformed file: how many leading bytes the transform never changes.
    prefixes: Mutex<HashMap<usize, u64>>,
    wholes: Mutex<WholeCache>,
    /// `--trace`: files already logged, and the log.
    trace: Option<Mutex<(HashSet<usize>, File)>>,
}

/// Bytes read from the start of a transformed file to find its untouched prefix (the
/// package summary is a few KiB).
const HEAD_BYTES: u64 = 256 * 1024;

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
        /// The file is stored with a whole-file transform (the Unreal texture
        /// transform): reads past its untouched prefix need the whole decoded file.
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

impl Blocks {
    fn cached(&self, id: u32) -> Option<Arc<Vec<u8>>> {
        let tick = self.clock.fetch_add(1, Ordering::Relaxed);
        let mut c = self.cache.lock().expect("cache lock");
        c.map.get_mut(&id).map(|e| {
            e.1 = tick;
            e.0.clone()
        })
    }

    /// A decoded block: from the cache, by waiting for a decode already in progress
    /// (read-ahead or another reader), or by decoding it here.
    fn get(&self, id: u32) -> winfsp::Result<Arc<Vec<u8>>> {
        loop {
            if let Some(b) = self.cached(id) {
                return Ok(b);
            }
            let mut inflight = self.inflight.lock().expect("inflight lock");
            if inflight.contains(&id) {
                while inflight.contains(&id) {
                    inflight = self.done.wait(inflight).expect("inflight wait");
                }
                continue;
            }
            inflight.insert(id);
            break;
        }
        self.decode_claimed(id)
    }

    /// Decode a block this thread has claimed in `inflight`, cache it, release the claim.
    fn decode_claimed(&self, id: u32) -> winfsp::Result<Arc<Vec<u8>>> {
        let result = self.decode_insert(id);
        self.inflight.lock().expect("inflight lock").remove(&id);
        self.done.notify_all();
        result
    }

    fn decode_insert(&self, id: u32) -> winfsp::Result<Arc<Vec<u8>>> {
        let tick = self.clock.fetch_add(1, Ordering::Relaxed);
        let mut buf = Vec::new();
        self.store
            .decode_block(id, &mut buf)
            .map_err(|_| winfsp::FspError::from(STATUS_INVALID_PARAMETER))?;
        if self.verbose {
            eprintln!("decode block {id} ({} bytes)", buf.len());
        }
        let data = Arc::new(buf);
        let mut c = self.cache.lock().expect("cache lock");
        c.bytes += data.len();
        c.map.insert(id, (data.clone(), tick));
        while c.bytes > c.cap && c.map.len() > 1 {
            let (&old, _) = c
                .map
                .iter()
                .filter(|(k, _)| **k != id)
                .min_by_key(|(_, v)| v.1)
                .expect("more than one entry");
            if let Some((v, _)) = c.map.remove(&old) {
                c.bytes -= v.len();
            }
        }
        Ok(data)
    }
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
            NodeKind::File(i) => (ATTR_NORMAL, self.blocks.store.index().files[*i].size),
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
        let idx = self.blocks.store.index();
        let f = &idx.files[file];
        let mut starts = Vec::with_capacity(f.chunks.len() + 1);
        let mut acc = 0u64;
        for &c in &f.chunks {
            starts.push(acc);
            acc += u64::from(idx.chunks[c as usize].len);
        }
        starts.push(acc);
        Arc::new(starts)
    }

    /// Queue the next few blocks of a file, starting at chunk `from`, for decoding by
    /// the read-ahead workers.
    fn read_ahead(&self, f: &tenfold_store::index::FileEntry, from: usize) {
        let idx = self.blocks.store.index();
        let mut queued = 0;
        let mut last = u32::MAX;
        for &cid in f.chunks.iter().skip(from).take(256) {
            let b = idx.chunks[cid as usize].block;
            if b == last {
                continue;
            }
            last = b;
            let cached = self
                .blocks
                .cache
                .lock()
                .expect("cache lock")
                .map
                .contains_key(&b);
            if !cached
                && self
                    .blocks
                    .inflight
                    .lock()
                    .expect("inflight lock")
                    .insert(b)
            {
                let _ = self.prefetch.lock().expect("prefetch lock").send(b);
            }
            queued += 1;
            if queued == READ_AHEAD_BLOCKS {
                break;
            }
        }
    }

    fn read_store(
        &self,
        file: usize,
        starts: &[u64],
        buf: &mut [u8],
        offset: u64,
    ) -> winfsp::Result<u32> {
        let idx = self.blocks.store.index();
        let f = &idx.files[file];
        if offset >= f.size {
            return Err(STATUS_END_OF_FILE.into());
        }
        let end = (offset + buf.len() as u64).min(f.size);
        let mut ci = starts.partition_point(|&s| s <= offset) - 1;
        let mut written = 0usize;
        while ci < f.chunks.len() && starts[ci] < end {
            let c = &idx.chunks[f.chunks[ci] as usize];
            let block = self.blocks.get(c.block)?;
            let cs = starts[ci];
            let from = offset.max(cs) - cs;
            let to = end.min(cs + u64::from(c.len)) - cs;
            let src = &block[c.offset as usize + from as usize..c.offset as usize + to as usize];
            buf[written..written + src.len()].copy_from_slice(src);
            written += src.len();
            ci += 1;
        }
        self.read_ahead(f, ci);
        Ok(written as u32)
    }

    /// How many leading bytes of transformed file `file` read the same with or without
    /// the transform (0 if unknown). Found once per file from its summary.
    fn untouched_prefix(&self, file: usize, starts: &[u64]) -> u64 {
        if let Some(&p) = self.prefixes.lock().expect("prefix lock").get(&file) {
            return p;
        }
        let size = self.blocks.store.index().files[file].size;
        let mut head = vec![0u8; size.min(HEAD_BYTES) as usize];
        let p = match self.read_store(file, starts, &mut head, 0) {
            Ok(n) if n as usize == head.len() => {
                unreal::transform::untouched_prefix(&head, size as usize) as u64
            }
            _ => 0,
        };
        self.prefixes.lock().expect("prefix lock").insert(file, p);
        p
    }

    /// Transformed file `file`, decoded whole and untransformed. Decoded once while it
    /// stays in the cache, however many handles read it; concurrent first reads wait for
    /// one decode.
    fn whole_file(&self, file: usize) -> winfsp::Result<Arc<Vec<u8>>> {
        let tick = self.blocks.clock.fetch_add(1, Ordering::Relaxed);
        let cell = {
            let mut w = self.wholes.lock().expect("whole lock");
            let e = w
                .map
                .entry(file)
                .or_insert_with(|| (WholeCell::default(), 0, 0));
            e.1 = tick;
            e.0.clone()
        };
        let data = cell.get_or_init(|| {
            let mut buf = Vec::new();
            self.blocks
                .store
                .read_file_into(file, &mut buf)
                .ok()
                .map(|()| Arc::new(buf))
        });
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
                    NodeKind::File(i) if self.blocks.store.index().files[*i].transform != 0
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
                    if let Some(t) = &self.trace {
                        let mut t = t.lock().expect("trace lock");
                        if t.0.insert(*i) {
                            let path = &self.blocks.store.index().files[*i].path;
                            let _ = writeln!(t.1, "{path}");
                        }
                    }
                    let size = self.blocks.store.index().files[*i].size;
                    let end = (offset + buffer.len() as u64).min(size);
                    if !*transformed || end <= self.untouched_prefix(*i, s) {
                        return self.read_store(*i, s, buffer, offset);
                    }
                    let data = self.whole_file(*i)?;
                    let Some(rest) = data.get(offset as usize..).filter(|r| !r.is_empty()) else {
                        return Err(STATUS_END_OF_FILE.into());
                    };
                    let n = rest.len().min(buffer.len());
                    buffer[..n].copy_from_slice(&rest[..n]);
                    Ok(n as u32)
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
        out.total_size = self.blocks.store.index().logical_bytes();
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
    let blocks = Arc::new(Blocks {
        store,
        cache: Mutex::new(BlockCache {
            map: HashMap::new(),
            bytes: 0,
            cap: args.cache_mib << 20,
        }),
        clock: AtomicU64::new(0),
        inflight: Mutex::new(HashSet::new()),
        done: Condvar::new(),
        verbose: args.verbose,
    });
    let (tx_prefetch, rx_prefetch) = mpsc::channel::<u32>();
    let rx_prefetch = Arc::new(Mutex::new(rx_prefetch));
    for _ in 0..READ_AHEAD_WORKERS {
        let blocks = blocks.clone();
        let rx = rx_prefetch.clone();
        std::thread::spawn(move || loop {
            let next = rx.lock().expect("prefetch rx").recv();
            let Ok(id) = next else { return };
            // read_ahead claimed `id` in `inflight` before queueing it.
            let _ = blocks.decode_claimed(id);
        });
    }
    let fsys = TenfoldFs {
        tree,
        blocks: blocks.clone(),
        time: filetime_now(),
        prefetch: Mutex::new(tx_prefetch),
        prefixes: Mutex::new(HashMap::new()),
        wholes: Mutex::new(WholeCache {
            map: HashMap::new(),
            bytes: 0,
            cap: args.file_cache_mib << 20,
        }),
        trace: match &args.trace {
            Some(p) => Some(Mutex::new((
                HashSet::new(),
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .with_context(|| format!("open trace {}", p.display()))?,
            ))),
            None => None,
        },
    };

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
        .file_info_timeout(1000)
        .filesystem_name("tenfold");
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

    let (tx, rx) = std::sync::mpsc::channel();
    ctrlc_channel(tx)?;
    let _ = rx.recv();
    eprintln!("unmounting");
    host.stop();
    host.unmount();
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
