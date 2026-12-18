//! Format-aware handling of Unreal Engine 4 packages (`.uasset`, `.umap`).
//!
//! `package` parses the header and tables, `texture` locates cooked texture mips, and
//! `probe` splits files into regions for compressibility measurements.

pub mod bcn;
pub mod bcnmodel;
pub mod package;
pub mod probe;
pub mod synth;
pub mod texture;
pub mod transform;
