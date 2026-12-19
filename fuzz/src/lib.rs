//! Fuzz bodies shared by the libFuzzer targets in `fuzz_targets/` and by the deterministic
//! in-repo fuzzer (`crates/tenfold-store/tests/fuzz_corrupt.rs`, which includes this file
//! with `#[path]`). One input format per body, so a libFuzzer artifact replays in the
//! in-repo fuzzer and the other way round.
//!
//! Contract for every body: return normally. Decoders may return an error or wrong bytes;
//! panics, hangs and unbounded allocation are bugs. The returned `bool` says whether the
//! input was accepted (decoded without error), which the in-repo fuzzer uses to report
//! how deep its mutations get.

use tenfold_store::codec::{decompress_into, BlockCodec};
use tenfold_store::dict::Dict;
use tenfold_store::index::Index;
use tenfold_store::tfz::filter;

/// Largest output a decoder body is asked for.
pub const MAX_OUT: usize = 1 << 20;
/// Largest input a round-trip body compresses.
pub const MAX_ROUNDTRIP_IN: usize = 256 * 1024;
/// Largest input a round-trip body compresses at a context-mixing level (slow encoder).
pub const MAX_ROUNDTRIP_CM_IN: usize = 32 * 1024;

/// `out_len:u32` then a tfz block, decoded into `out_len % (MAX_OUT + 1)` bytes.
pub fn tfz_decompress(data: &[u8]) -> bool {
    let Some((head, src)) = data.split_first_chunk::<4>() else {
        return false;
    };
    let out_len = u32::from_le_bytes(*head) as usize % (MAX_OUT + 1);
    let mut dst = vec![0u8; out_len];
    tenfold_store::tfz::decompress(src, &mut dst).is_ok()
}

/// `level:u8` then bytes: compress at `level % MAX_LEVEL + 1`, decompress, compare. The
/// slow context-mixing levels get a smaller input cap.
pub fn tfz_roundtrip(data: &[u8]) -> bool {
    let Some((&level, input)) = data.split_first() else {
        return false;
    };
    let level = level % tenfold_store::tfz::MAX_LEVEL + 1;
    let cap = if level >= tenfold_store::tfz::CM_LEVEL {
        MAX_ROUNDTRIP_CM_IN
    } else {
        MAX_ROUNDTRIP_IN
    };
    let input = &input[..input.len().min(cap)];
    let enc = tenfold_store::tfz::compress(input, level);
    let mut out = vec![0u8; input.len()];
    tenfold_store::tfz::decompress(&enc, &mut out).expect("own output must decode");
    assert_eq!(out, input, "level {level}");
    true
}

/// `dict_len:u16 out_len:u32 dict[dict_len]` then a tfz block, decoded with that dictionary
/// into `out_len % (MAX_OUT + 1)` bytes. A zero-length dictionary is rejected up front.
pub fn tfz_dict_decompress(data: &[u8]) -> bool {
    let Some((head, rest)) = data.split_first_chunk::<6>() else {
        return false;
    };
    let dict_len = u16::from_le_bytes([head[0], head[1]]) as usize;
    let out_len = u32::from_le_bytes([head[2], head[3], head[4], head[5]]) as usize % (MAX_OUT + 1);
    if rest.len() < dict_len {
        return false;
    }
    let (dict, block) = rest.split_at(dict_len);
    let Ok(dict) = Dict::new(dict.to_vec()) else {
        return false;
    };
    let mut dst = vec![0u8; out_len];
    tenfold_store::tfz::decompress_dict(block, &mut dst, Some(&dict)).is_ok()
}

/// `level:u8 dict_len:u16 dict[dict_len]` then bytes: compress with the dictionary at
/// `level % 9 + 1`, decompress with it, compare.
pub fn tfz_dict_roundtrip(data: &[u8]) -> bool {
    let Some((head, rest)) = data.split_first_chunk::<3>() else {
        return false;
    };
    let level = head[0] % 9 + 1;
    let dict_len = u16::from_le_bytes([head[1], head[2]]) as usize;
    if rest.len() < dict_len {
        return false;
    }
    let (dict, input) = rest.split_at(dict_len);
    let Ok(dict) = Dict::new(dict.to_vec()) else {
        return false;
    };
    let input = &input[..input.len().min(MAX_ROUNDTRIP_IN)];
    let (enc, _) = tenfold_store::tfz::compress_with_dict(input, level, &dict);
    let mut out = vec![0u8; input.len()];
    tenfold_store::tfz::decompress_dict(&enc, &mut out, Some(&dict))
        .expect("own output must decode");
    assert_eq!(out, input, "level {level}");
    true
}

/// `count:u32` then a Huffman section payload (`lens[128] len0..2:u32 streams`).
///
/// The `huffman` module is private to `tenfold-store`, so the payload is framed as the
/// literal section of an otherwise empty tfz block and decoded through `tfz::decompress`.
/// With no tokens the block is valid exactly when the Huffman section decodes to `count`
/// literals, so acceptance means the payload was a well-formed Huffman section.
pub fn huffman_decode(data: &[u8]) -> bool {
    let Some((head, payload)) = data.split_first_chunk::<4>() else {
        return false;
    };
    let count = u32::from_le_bytes(*head) as usize % (MAX_OUT + 1);

    // filter None, current format version, flags 0, sequences 0, then six sections.
    let mut block = vec![0u8, tenfold_store::tfz::VERSION, 0, 0, 0, 0, 0];
    block.push(1); // literals: Huffman
    block.extend_from_slice(&(count as u32).to_le_bytes());
    block.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    block.extend_from_slice(payload);
    for _ in 0..5 {
        block.extend_from_slice(&[0; 9]); // empty raw section
    }
    let mut dst = vec![0u8; count];
    tenfold_store::tfz::decompress(&block, &mut dst).is_ok()
}

/// `filter:u8` then bytes: `undo` accepts any bytes, `apply` then `undo` is the identity
/// and a wrong output length is an error.
pub fn filter_undo(data: &[u8]) -> bool {
    let Some((&sel, bytes)) = data.split_first() else {
        return false;
    };
    let f = filter::ALL[sel as usize % filter::ALL.len()];

    let mut out = vec![0u8; bytes.len()];
    filter::undo(f, bytes, &mut out).expect("same length");

    let enc = filter::apply(f, bytes);
    assert_eq!(enc.len(), bytes.len());
    let mut back = vec![0u8; bytes.len()];
    filter::undo(f, &enc, &mut back).expect("same length");
    assert_eq!(back, bytes, "{f:?}");

    let mut wrong = vec![0u8; bytes.len() + 1];
    assert!(filter::undo(f, bytes, &mut wrong).is_err());
    true
}

/// `Index::decode` returns an error, or an index that re-encodes and re-decodes equal.
pub fn index_decode(data: &[u8]) -> bool {
    let Ok(index) = Index::decode(data) else {
        return false;
    };
    let mut buf = Vec::new();
    index.encode(&mut buf).expect("encode to a Vec");
    assert_eq!(Index::decode(&buf).expect("re-decode"), index);
    true
}

/// The uncompressed body of a slim (version 5) index: `decode_slim_body` returns an
/// error, or an index whose body re-encodes and re-decodes equal.
pub fn index_slim_body(data: &[u8]) -> bool {
    let Ok(index) = tenfold_store::index::decode_slim_body(data) else {
        return false;
    };
    assert!(index.slim);
    let body = index.slim_body();
    assert_eq!(
        tenfold_store::index::decode_slim_body(&body).expect("re-decode"),
        index
    );
    true
}

/// `tag:u8 out_len:u32` then bytes: any block codec (raw, lz4, zstd, tfz) against
/// arbitrary input and output length.
pub fn codec_decompress(data: &[u8]) -> bool {
    let Some((head, src)) = data.split_first_chunk::<5>() else {
        return false;
    };
    let Ok(tag) = BlockCodec::from_u8(head[0] % 5) else {
        return false;
    };
    let out_len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize % (MAX_OUT + 1);
    let mut dst = vec![0u8; out_len];
    decompress_into(tag, src, &mut dst).is_ok()
}

/// Largest texture region the BCn bodies decode (the model codes a few MB/s).
pub const MAX_REGION: usize = 64 * 1024;

/// Texture region kinds, picked by a selector byte.
const BCN_KINDS: [tenfold_store::unreal::texture::Bcn; 4] = {
    use tenfold_store::unreal::texture::Bcn;
    [Bcn::Bc1, Bcn::Bc3, Bcn::Bc4, Bcn::Bc5]
};

/// `id:u8 kind:u8 blocks_x:u16` then stored region bytes (at most `MAX_REGION`): undo
/// transform `id` (planes, the BCn model, or an unknown id) on one region.
pub fn unreal_region_undo(data: &[u8]) -> bool {
    use tenfold_store::unreal::transform::Region;
    let Some((head, stored)) = data.split_first_chunk::<4>() else {
        return false;
    };
    let stored = &stored[..stored.len().min(MAX_REGION)];
    let region = Region {
        kind: BCN_KINDS[head[1] as usize % 4],
        blocks_x: usize::from(u16::from_le_bytes([head[2], head[3]])),
        range: 0..stored.len(),
    };
    let mut out = vec![0u8; stored.len()];
    let ok = region.undo(head[0] % 4, stored, &mut out).is_ok();
    let mut wrong = vec![0u8; stored.len() + 1];
    assert!(region.undo(head[0] % 4, stored, &mut wrong).is_err());
    ok
}

/// `kind:u8 blocks_x:u8` then mip bytes (at most `MAX_REGION`): the BCn model codes any
/// bytes and decodes them back exactly.
pub fn bcn_model_roundtrip(data: &[u8]) -> bool {
    use tenfold_store::unreal::bcnmodel;
    let Some((head, mip)) = data.split_first_chunk::<2>() else {
        return false;
    };
    let mip = &mip[..mip.len().min(MAX_REGION)];
    let kind = BCN_KINDS[head[0] as usize % 4];
    let blocks_x = usize::from(head[1]);
    let stream = bcnmodel::encode(kind, blocks_x, mip);
    let mut out = vec![0u8; mip.len()];
    bcnmodel::decode(kind, blocks_x, &stream, &mut out).expect("own stream decodes");
    assert_eq!(out, mip);
    true
}
