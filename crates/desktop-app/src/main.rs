//! Thin executable entry point for the reusable desktop shell.
#![forbid(unsafe_code)]
#![cfg_attr(
    all(windows, not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]

fn main() {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned());
    if let Err(error) = paseo_desktop::start_with(args, paseo_desktop_app::host()) {
        eprintln!("paseo-desktop: {error}");
        std::process::exit(2);
    }
}
