//! tenfold-share: hand a store to someone else.
//!
//! - [`manifest`]: `manifest.json` (every file of a store with size and BLAKE3), and
//!   [`manifest::check_store`] to check a folder that arrived by any means.
//! - [`fetch`]: resumable, verified download of a store over HTTP(S).
//! - [`serve`]: a small hardened HTTP server for one store, to fetch from.
//! - [`keep_awake`]: keep the computer from sleeping while it serves.
//! - [`limit`]: a speed limit shared by a download's or a server's connections.
//! - [`lineage`]: which earlier copies a store was updated from (`lineage.json`).
//!
//! Every long operation takes a [`tenfold_store::Reporter`] for progress and cancel.
//! See `docs/sharing.md`.

pub mod fetch;
pub mod keep_awake;
pub mod limit;
pub mod lineage;
pub mod manifest;
pub mod serve;

pub use fetch::{
    fetch, fetch_lineage, fetch_manifest, gave_up, redact_url, FetchOptions, FetchReport, GaveUp,
};
pub use limit::RateLimit;
pub use lineage::{read_lineage, write_lineage, Lineage};
pub use manifest::{
    build_manifest, build_manifest_reusing, check_store, read_manifest, refresh_index_entry,
    write_manifest, write_manifest_reusing, CheckReport, Manifest, ManifestEntry, Problem,
};
