//! The hot list: a range trace resolved to the store blocks it needs, in first-use
//! order, each block once.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use tenfold_store::index::Index;
use tenfold_store::order::Touch;
use tenfold_store::unreal;
use tenfold_store::unreal::transform::Region;

/// Blocks in the order a recorded load first needs them.
#[derive(Debug, Default)]
pub struct HotList {
    pub blocks: Vec<u32>,
    pos: HashMap<u32, usize>,
    /// Trace lines resolved to at least one block.
    pub touches: usize,
    /// Trace lines naming no file in the store.
    pub unmatched: usize,
    /// Trace lines that matched a file but no bytes of it (empty file, range past EOF).
    pub empty: usize,
    /// Transformed files that needed every block: a whole-file touch, or a ranged touch
    /// of a file without a region table.
    pub whole_files: usize,
}

impl HotList {
    pub fn from_blocks(blocks: Vec<u32>) -> Self {
        let mut list = HotList::default();
        let mut seen = HashSet::new();
        for b in blocks {
            list.push(&mut seen, b);
        }
        list
    }

    fn push(&mut self, seen: &mut HashSet<u32>, b: u32) {
        if seen.insert(b) {
            self.pos.insert(b, self.blocks.len());
            self.blocks.push(b);
        }
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Position of `block` in the list.
    pub fn position(&self, block: u32) -> Option<usize> {
        self.pos.get(&block).copied()
    }

    /// The read-ahead window after position `p`: the next `k` hot blocks.
    pub fn window(&self, p: usize, k: usize) -> &[u32] {
        let start = p.saturating_add(1).min(self.blocks.len());
        let end = start.saturating_add(k).min(self.blocks.len());
        &self.blocks[start..end]
    }
}

/// How many leading blocks of `hot` fit in `budget` decoded bytes.
pub fn prewarm_len(hot: &[u32], ulen: impl Fn(u32) -> u64, budget: u64) -> usize {
    let mut total = 0u64;
    for (i, &b) in hot.iter().enumerate() {
        total = total.saturating_add(ulen(b));
        if total > budget {
            return i;
        }
    }
    hot.len()
}

/// Start offset of each chunk of `file`, plus the file size at the end.
pub fn chunk_starts(index: &Index, file: usize) -> Vec<u64> {
    let f = &index.files[file];
    let mut starts = Vec::with_capacity(f.chunks.len() + 1);
    let mut acc = 0u64;
    for &c in &f.chunks {
        starts.push(acc);
        acc += u64::from(index.chunks[c as usize].len);
    }
    starts.push(acc);
    starts
}

/// The mount's lookup key for a relative path: `/`-separated, empty components
/// dropped, lower case.
pub fn path_key(path: &str) -> String {
    path.split(['/', '\\'])
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("/")
        .to_lowercase()
}

/// Lower-case path -> file index, as the mount's tree resolves names (a later file
/// with the same folded path wins).
pub fn path_map(index: &Index) -> HashMap<String, usize> {
    index
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| (path_key(&f.path), i))
        .collect()
}

/// Transformed files that some ranged touch reads, in first-touch order: the files
/// whose region table [`resolve`] will ask for.
pub fn table_files(index: &Index, touches: &[Touch], paths: &HashMap<String, usize>) -> Vec<usize> {
    let mut seen = HashSet::new();
    touches
        .iter()
        .filter(|t| t.range.is_some())
        .filter_map(|t| paths.get(&path_key(&t.path)).copied())
        .filter(|&i| index.files[i].transform != 0 && seen.insert(i))
        .collect()
}

/// Resolve `touches` to a hot list. Paths match case-insensitively; ranges are
/// clamped to the file and mapped to the blocks of the chunks they overlap. In a file
/// stored with the Unreal texture transform the mount undoes one whole texture region
/// at a time, so a range also needs every region it overlaps, whole
/// ([`unreal::transform::read_extent`], the rule the ingest hot pass uses too);
/// `regions` gives a file's region table (None = unknown: the mount reads the file
/// whole, so every range needs every block). Unknown paths and empty ranges are
/// counted and skipped.
pub fn resolve(
    index: &Index,
    touches: &[Touch],
    paths: &HashMap<String, usize>,
    mut regions: impl FnMut(usize) -> Option<Arc<Vec<Region>>>,
) -> HotList {
    let mut list = HotList::default();
    let mut seen = HashSet::new();
    let mut starts: HashMap<usize, Vec<u64>> = HashMap::new();
    let mut tables: HashMap<usize, Option<Arc<Vec<Region>>>> = HashMap::new();
    let mut whole: HashSet<usize> = HashSet::new();
    for t in touches {
        let Some(&file) = paths.get(&path_key(&t.path)) else {
            list.unmatched += 1;
            continue;
        };
        let f = &index.files[file];
        let mut r: Range<u64> = match &t.range {
            Some(r) => r.start.min(f.size)..r.end.min(f.size),
            None => 0..f.size,
        };
        if r.start >= r.end {
            list.empty += 1;
            continue;
        }
        if f.transform != 0 && r != (0..f.size) {
            r = match tables.entry(file).or_insert_with(|| regions(file)) {
                Some(t) => unreal::transform::read_extent(t, r),
                None => 0..f.size,
            };
        }
        if f.transform != 0 && r == (0..f.size) && whole.insert(file) {
            list.whole_files += 1;
        }
        let s = starts
            .entry(file)
            .or_insert_with(|| chunk_starts(index, file));
        let mut ci = s.partition_point(|&x| x <= r.start).saturating_sub(1);
        while ci < f.chunks.len() && s[ci] < r.end {
            list.push(&mut seen, index.chunks[f.chunks[ci] as usize].block);
            ci += 1;
        }
        list.touches += 1;
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{blocks_of, file, small_store};

    fn touch(path: &str, range: Option<Range<u64>>) -> Touch {
        Touch {
            path: path.into(),
            range,
        }
    }

    #[test]
    fn ranges_map_to_blocks_in_first_use_order() {
        let tmp = tempfile::tempdir().unwrap();
        let store = small_store(tmp.path());
        let idx = store.index();
        let paths = path_map(idx);
        let a = file(&store, "Data/A.bin");
        let b = file(&store, "Data/b.txt");
        let touches = [
            touch("data\\a.BIN", Some(300_000..300_001)),
            touch("Data/b.txt", None),
            touch("missing.bin", None),
            touch("Data/A.bin", Some(0..70_000)),
            touch("Data/A.bin", Some(5_000_000..6_000_000)),
            touch("empty.txt", None),
            touch("Data/A.bin", Some(0..10)),
        ];
        let list = resolve(idx, &touches, &paths, |_| unreachable!("no transforms"));
        let mut want = Vec::new();
        for blocks in [
            blocks_of(&store, a, 300_000, 300_001),
            blocks_of(&store, b, 0, u64::MAX),
            blocks_of(&store, a, 0, 70_000),
        ] {
            for x in blocks {
                if !want.contains(&x) {
                    want.push(x);
                }
            }
        }
        assert_eq!(list.blocks, want);
        assert!(list.len() > 3, "the test store spans several blocks");
        assert_eq!(list.touches, 4);
        assert_eq!(list.unmatched, 1);
        assert_eq!(list.empty, 2);
        for (i, &x) in list.blocks.iter().enumerate() {
            assert_eq!(list.position(x), Some(i));
        }
    }

    #[test]
    fn budget_and_window() {
        let ulen = |b: u32| u64::from(b) * 10;
        let hot = [1u32, 2, 3, 4];
        assert_eq!(prewarm_len(&hot, ulen, 0), 0);
        assert_eq!(prewarm_len(&hot, ulen, 29), 1);
        assert_eq!(prewarm_len(&hot, ulen, 30), 2);
        assert_eq!(prewarm_len(&hot, ulen, u64::MAX), 4);
        let list = HotList::from_blocks(vec![5, 6, 5, 7, 8]);
        assert_eq!(list.blocks, [5, 6, 7, 8]);
        assert_eq!(list.window(0, 2), [6, 7]);
        assert_eq!(list.window(2, 5), [8]);
        assert!(list.window(3, 5).is_empty());
        assert!(list.window(usize::MAX, usize::MAX).is_empty());
    }

    #[test]
    fn hostile_trace_text_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let store = small_store(tmp.path());
        let text = "\u{0}\t\t\n../../x\t1\t2\nData/A.bin\t18446744073709551615\t1\n\
                    Data/A.bin\t1\t18446744073709551615\n///\nDATA//A.BIN\t599999\t99\n";
        let touches = tenfold_store::order::parse_trace(text);
        let list = resolve(store.index(), &touches, &path_map(store.index()), |_| None);
        let a = file(&store, "Data/A.bin");
        // Overflowing ranges mean the whole file; the last line is a tail range.
        assert_eq!(list.blocks, blocks_of(&store, a, 0, u64::MAX));
    }
}
