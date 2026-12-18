//! The tenfold desktop app (Windows). Release builds have no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    tenfold_app::ui::run()
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("The tenfold app runs on Windows only. Use the `tenfold` command-line tool here.");
    std::process::ExitCode::FAILURE
}
