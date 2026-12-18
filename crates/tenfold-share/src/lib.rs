//! tenfold-share: hand a store to someone else.
//!
//! - [`manifest`]: `manifest.json` (every file of a store with size and BLAKE3), and
//!   [`manifest::check_store`] to check a folder that arrived by any means.
//! - [`fetch`]: resumable, verified download of a store over HTTP(S).
//! - [`serve`]: a small hardened HTTP server for one store, to fetch from.
//!
//! Every long operation takes a [`tenfold_store::Reporter`] for progress and cancel.
//! See `docs/sharing.md`.

pub mod fetch;
pub mod manifest;
pub mod serve;

pub use fetch::{fetch, FetchOptions, FetchReport};
pub use manifest::{
    build_manifest, check_store, read_manifest, refresh_index_entry, write_manifest, CheckReport,
    Manifest, ManifestEntry, Problem,
};
