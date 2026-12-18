//! Dedup analysis of a store, computed from its index alone (no pack reads).

use std::collections::HashMap;

use crate::index::Index;

/// Chunks referenced by more files than this are not used to pick a best-matching
/// partner for near-duplicate detection (a shared zero block would link everything).
const MAX_PARTNER_FANOUT: usize = 64;

/// A group of identical files.
#[derive(Clone, Debug)]
pub struct DuplicateGroup {
    pub size: u64,
    pub paths: Vec<String>,
}

impl DuplicateGroup {
    /// Bytes saved by storing one copy instead of all of them.
    pub fn wasted_bytes(&self) -> u64 {
        self.size * (self.paths.len() as u64 - 1)
    }
}

/// A file whose chunks are mostly shared with one other file.
#[derive(Clone, Debug)]
pub struct NearDuplicate {
    pub path: String,
    pub partner: String,
    pub size: u64,
    /// Bytes of this file's distinct chunks that the partner also holds.
    pub shared_bytes: u64,
}

impl NearDuplicate {
    pub fn share(&self) -> f64 {
        self.shared_bytes as f64 / self.size as f64
    }
}

#[derive(Clone, Debug, Default)]
pub struct DedupReport {
    pub files: u64,
    pub logical_bytes: u64,
    /// Extra copies of byte-identical non-empty files (a group of n adds n - 1).
    pub duplicate_files: u64,
    pub duplicate_file_bytes: u64,
    pub duplicate_groups: u64,
    /// Total size of all distinct chunks.
    pub unique_chunk_bytes: u64,
    /// Bytes removed by chunk dedup (logical - unique), including whole-file duplicates.
    pub chunk_saved_bytes: u64,
    /// Part of `chunk_saved_bytes` that is not explained by whole-file duplicates.
    pub partial_saved_bytes: u64,
    /// Groups sorted by wasted bytes, biggest first, at most `top` of them.
    pub top_groups: Vec<DuplicateGroup>,
    /// Files that are not exact duplicates of another file but share at least
    /// `min_share` of their bytes with one. Sorted by shared bytes, at most `top`.
    pub near_duplicates: Vec<NearDuplicate>,
    /// Number of near-duplicate files before the `top` cut.
    pub near_duplicate_count: u64,
}

/// Analyse `idx`. `top` limits the listed groups and near-duplicates; `min_share`
/// (0..=1) is the share of a file's bytes another file must hold to count as near.
pub fn dedup_report(idx: &Index, top: usize, min_share: f64) -> DedupReport {
    let logical_bytes = idx.logical_bytes();
    let unique_chunk_bytes: u64 = idx.chunks.iter().map(|c| u64::from(c.len)).sum();

    let mut by_hash: HashMap<&[u8; 32], Vec<usize>> = HashMap::new();
    for (i, f) in idx.files.iter().enumerate().filter(|(_, f)| f.size > 0) {
        by_hash.entry(&f.hash).or_default().push(i);
    }
    let mut groups: Vec<DuplicateGroup> = by_hash
        .values()
        .filter(|v| v.len() > 1)
        .map(|v| DuplicateGroup {
            size: idx.files[v[0]].size,
            paths: v.iter().map(|&i| idx.files[i].path.clone()).collect(),
        })
        .collect();
    groups.sort_by(|a, b| {
        b.wasted_bytes()
            .cmp(&a.wasted_bytes())
            .then_with(|| a.paths[0].cmp(&b.paths[0]))
    });
    let duplicate_file_bytes: u64 = groups.iter().map(DuplicateGroup::wasted_bytes).sum();
    let duplicate_files: u64 = groups.iter().map(|g| g.paths.len() as u64 - 1).sum();
    let duplicate_groups = groups.len() as u64;
    groups.truncate(top);

    let chunk_saved_bytes = logical_bytes.saturating_sub(unique_chunk_bytes);
    let (near_duplicates, near_duplicate_count) = near_duplicates(idx, &by_hash, top, min_share);

    DedupReport {
        files: idx.files.len() as u64,
        logical_bytes,
        duplicate_files,
        duplicate_file_bytes,
        duplicate_groups,
        unique_chunk_bytes,
        chunk_saved_bytes,
        partial_saved_bytes: chunk_saved_bytes.saturating_sub(duplicate_file_bytes),
        top_groups: groups,
        near_duplicates,
        near_duplicate_count,
    }
}

fn near_duplicates(
    idx: &Index,
    by_hash: &HashMap<&[u8; 32], Vec<usize>>,
    top: usize,
    min_share: f64,
) -> (Vec<NearDuplicate>, u64) {
    // Distinct files per chunk.
    let mut owners: Vec<Vec<u32>> = vec![Vec::new(); idx.chunks.len()];
    for (fi, f) in idx.files.iter().enumerate() {
        let mut ids = f.chunks.clone();
        ids.sort_unstable();
        ids.dedup();
        for c in ids {
            owners[c as usize].push(fi as u32);
        }
    }

    let mut found = Vec::new();
    let mut shared: HashMap<u32, u64> = HashMap::new();
    for (fi, f) in idx.files.iter().enumerate() {
        let exact_dup = f.size == 0 || by_hash.get(&f.hash).is_some_and(|v| v.len() > 1);
        if exact_dup {
            continue;
        }
        shared.clear();
        let mut ids = f.chunks.clone();
        ids.sort_unstable();
        ids.dedup();
        for c in ids {
            let o = &owners[c as usize];
            if o.len() > MAX_PARTNER_FANOUT {
                continue;
            }
            let len = u64::from(idx.chunks[c as usize].len);
            for &other in o.iter().filter(|&&other| other as usize != fi) {
                *shared.entry(other).or_default() += len;
            }
        }
        // Ties go to the lowest file index so output is deterministic.
        let best = shared
            .iter()
            .max_by_key(|&(&other, &bytes)| (bytes, std::cmp::Reverse(other)));
        if let Some((&other, &bytes)) = best {
            let n = NearDuplicate {
                path: f.path.clone(),
                partner: idx.files[other as usize].path.clone(),
                size: f.size,
                shared_bytes: bytes,
            };
            if n.share() >= min_share {
                found.push(n);
            }
        }
    }
    let count = found.len() as u64;
    found.sort_by(|a, b| {
        b.shared_bytes
            .cmp(&a.shared_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });
    found.truncate(top);
    (found, count)
}
