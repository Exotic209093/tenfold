//! The size/speed choices offered when packing, and what each one means for the store.
//!
//! Every preset uses 16 MiB blocks (the largest a store allows, and the `repack`
//! default) and 16 KiB average chunks: a store made to be downloaded and restored is
//! read whole, so large blocks only help. The presets differ in the codec:
//!
//! - Fast: zstd level 3. Packs at disk speed on most PCs; the largest store.
//! - Balanced: tfz level 6. Clearly smaller; packing is many times slower than Fast.
//!   Restoring is about as fast.
//! - Smallest: tfz level 10, the context-mixing tier. The smallest store, by a few
//!   percent over Balanced; packing is the slowest by far and restoring is slower too.

use serde::{Deserialize, Serialize};
use tenfold_store::{Codec, WriteOptions};

/// Uncompressed size of a block: 16 MiB, the largest a store accepts.
pub const BLOCK_SIZE: usize = 16 << 20;
/// Average content-defined chunk size.
pub const CHUNK_AVG: u32 = 16 << 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Preset {
    Fast,
    #[default]
    Balanced,
    Smallest,
}

impl Preset {
    pub const ALL: [Preset; 3] = [Preset::Fast, Preset::Balanced, Preset::Smallest];

    pub fn label(self) -> &'static str {
        match self {
            Preset::Fast => "Fast",
            Preset::Balanced => "Balanced (recommended)",
            Preset::Smallest => "Smallest",
        }
    }

    /// What it costs, in a sentence.
    pub fn cost(self) -> &'static str {
        match self {
            Preset::Fast => "Quickest to pack. The biggest download.",
            Preset::Balanced => {
                "A smaller download. Packing takes many times longer than Fast; \
                 installing is just as quick."
            }
            Preset::Smallest => {
                "The smallest download, but by far the slowest to pack (expect hours for \
                 a large game), and installing is many times slower too."
            }
        }
    }

    pub fn codec(self) -> Codec {
        match self {
            Preset::Fast => Codec::Zstd(3),
            Preset::Balanced => Codec::Tfz(6),
            Preset::Smallest => Codec::Tfz(10),
        }
    }

    pub fn write_options(self) -> WriteOptions {
        WriteOptions {
            codec: self.codec(),
            chunk_avg: CHUNK_AVG,
            block_size: BLOCK_SIZE,
            ..WriteOptions::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping() {
        assert_eq!(Preset::Fast.codec(), "zstd:3".parse().unwrap());
        assert_eq!(Preset::Balanced.codec(), "tfz:6".parse().unwrap());
        assert_eq!(Preset::Smallest.codec(), "tfz:10".parse().unwrap());
        assert_eq!(Preset::default(), Preset::Balanced);
        for p in Preset::ALL {
            let o = p.write_options();
            assert_eq!(o.block_size, 16 << 20);
            assert_eq!(o.chunk_avg, 16 << 10);
            assert!(!p.cost().is_empty());
        }
    }

    #[test]
    fn every_preset_writes_a_store() {
        // The options must be accepted by the writer (block and chunk limits).
        for p in Preset::ALL {
            let dir = tempfile::tempdir().unwrap();
            tenfold_store::Writer::create(&dir.path().join("s"), p.write_options()).unwrap();
        }
    }

    #[test]
    fn serde_names_are_stable() {
        // Saved in the settings file.
        assert_eq!(
            serde_json::to_string(&Preset::Smallest).unwrap(),
            "\"Smallest\""
        );
    }
}
