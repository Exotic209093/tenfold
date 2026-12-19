//! tenfold-app: a desktop app over the tenfold library for two people. The owner of a
//! game packs it into a store and shares it from their PC; a friend downloads the
//! store and installs it into their game library. See `docs/app.md`.
//!
//! Everything that can be tested without a window is a plain module here, built and
//! tested on every OS. The window ([`ui`], egui) and the Win32 calls ([`win`]) are
//! Windows-only, like the program itself.

pub mod attention;
pub mod download;
pub mod drafts;
pub mod errors;
pub mod estimate;
pub mod estimating;
pub mod eta;
pub mod format;
pub mod icons;
pub mod job;
pub mod library;
pub mod link;
pub mod mark;
pub mod ops;
pub mod presets;
pub mod reuse;
pub mod settings;
pub mod space;
pub mod steam;
pub mod suggest;
pub mod taskbar;
pub mod tunnel;
pub mod updating;

#[cfg(windows)]
pub mod ui;
#[cfg(windows)]
pub mod win;
#[cfg(windows)]
pub mod win_taskbar;
