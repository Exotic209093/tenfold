# Dedup and similarity: is there more to take?

Question (2026-12-18): the ARK store (427.91 GB of loose UE4 packages in 61.19 GB, 6.99x)
already shares identical 16 KiB chunks. Does near-identical data, edited inside a chunk or
similar without ever being byte-equal at chunk granularity, still cost a lot? If the best
option is worth under 2% of stored bytes, it is not built.

**Answer: no.** The best option measured is worth at most about 1% of the store, and an
upper bound on the whole category is about 2.3%. Nothing was built; the study tool stays.

## How it was measured

`tenfold dedup-study <install> --store <store> --unreal` (`crates/tenfold/src/study.rs`,
`crates/tenfold-store/src/study.rs`) reads the install in place and never writes to it.

- **Working set**: chosen from the store's own near-duplicate report (`stats --dedup`):
  both files of each pair with the most shared bytes, up to `--pair-gib`, plus every Nth
  file of `--slice-ext` up to `--slice-gib`, in the store's (extension, path) order. It
  is reproducible from the store alone, so no file list is kept.
- **Chunk sizes**: the working set is ingested with the real `Writer` at each average
  chunk size (tfz:6, 4 MiB blocks, `--unreal`, as close to the store as its recorded
  options allow), and unique bytes, pack bytes, chunk and reference counts and the actual
  index size are reported.
- **Upper bound**: for near-duplicate pairs (a already stored, b next to it), b's new
  chunks packed and compressed in blocks the way the store does, against one zstd stream
  with long-distance matching and a window covering both files (a then b, minus a alone).
  Both sides use zstd:3 so they compare. The long window finds every repeat inside and
  across chunks; block-level similarity grouping could only find less.
- **Whole store**: the per-file shared bytes of all 15,675 near-duplicate files, from the
  store index.

The run was capped at 3 threads and a small working set (5.37 GB: 7 pairs, 4 GiB, plus a
1 GiB `.uasset` slice) because the machine was in use; a planned 30 GB set and a
whole-install chunk scan were not run. Times below are from that capped run.

## Chunk size (working set, 962 files, 5.37 GB)

| chunk avg | chunks | refs | unique | packs | index (format 3) | stored | ratio |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 4 KiB | 591,008 | 1,018,762 | 3.16 GB | 1.08 GB | 30.2 MB | 1.11 GB | 4.82x |
| 8 KiB | 298,896 | 507,869 | 3.23 GB | 1.09 GB | 15.3 MB | 1.10 GB | 4.87x |
| 16 KiB (today) | 152,156 | 252,866 | 3.29 GB | 1.09 GB | 7.9 MB | 1.10 GB | 4.88x |
| 32 KiB | 76,576 | 126,458 | 3.34 GB | 1.10 GB | 4.0 MB | 1.10 GB | 4.88x |

Format 3 costs 44 bytes per chunk and 4 per reference (plus about 60 per file). 4 KiB
chunks find 4% fewer unique bytes, but the codec already found almost all of that inside
its 4 MiB blocks: packs shrink by about 10 MB (1%, at the printed precision), and the
index grows by 22 MB, so the store gets bigger. Store-wide the 4 KiB index would be about
4x today's 551 MB (an estimate from the chunk and reference counts scaling 4x). Even with
the slim index (format 5, about 2 bytes per chunk), the pack gain is about 1% on a set
picked to favour it and less on the whole store. Ingest time barely changed (356-378 s).

## Long-window bound (3 largest pairs of the set, zstd:3)

| pair | a | b | b's new chunks | b, blocks way | b, long window |
| --- | --- | --- | --- | --- | --- |
| a map in two content folders | 1,671.8 MB | 1,581.0 MB | 2.1 MB | 0.3 MB | 0.5 MB |
| a map and its mod copy | 314.1 MB | 313.4 MB | 46.7 MB | 9.7 MB | 0.4 MB |
| two mod maps | 134.7 MB | 164.4 MB | 47.1 MB | 15.1 MB | 13.9 MB |
| total | | 2,058.8 MB | 96.0 MB | 25.1 MB | 14.8 MB |

Chunk dedup leaves 4.7% of b's bytes as new chunks, and the blocks compress them to
25.1 MB, 1.2% of b. A long window over both files saves 41% of that (10.3 MB). It can
save a lot (the second pair) or almost nothing (the third).

## Whole store

The 15,675 near-duplicate files hold 11.33 GB that their partner does not (umap 10.04 GB,
uasset 1.07 GB, SM4 0.22 GB), counting both files of a pair, so this is high. At the
store's codec ratios (umap 10.48x, uasset 2.44x) that is about 1.4 GB stored, 2.3% of
61.19 GB. Removing all of it is the ceiling. At the 41% the long window got on the pairs
above, the gain is about 0.6 GB, 0.9% of the store. A buildable version (a similarity
sketch per chunk, grouping similar chunks into blocks within a bounded window) gets less
than an unbounded long window.

**Decision: under 2%, not built.** The store's size goes to unique data, not to
near-copies: `.uasset` is 75.8% of stored bytes at 2.44x. The roadmap's similarity
grouping (M3) is dropped for this kind of data, and the codec (`tfz`), not dedup, is
where the remaining size is.
