//! tenfold-mount: serve a tenfold store as a Windows drive or folder through WinFsp.
//!
//! Files from the store are read-only and decompressed on demand through a shared
//! decoded-block cache. `--writable` maps a folder inside the mount to a real folder
//! (for example a game's `Saved` folder), so programs that write there keep working.

#[cfg(windows)]
mod fs;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    fs::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("tenfold-mount needs Windows with WinFsp installed");
    std::process::exit(1);
}
