// Window-only launcher: no console window on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    let inputs: Vec<std::path::PathBuf> = std::env::args_os().skip(1).map(Into::into).collect();
    if let Err(e) = sunnystamp::gui::run(inputs) {
        eprintln!("{e:#}");
        std::process::exit(1);
    }
}
