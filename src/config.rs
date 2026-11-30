//! Per-user storage: the user's own watermark pair and a "tutorial seen" flag.
//!
//! Windows: %APPDATA%\SunnyStamp   macOS: ~/Library/Application Support/SunnyStamp
//! Linux:   $XDG_CONFIG_HOME/sunnystamp (or ~/.config/sunnystamp)

use std::path::PathBuf;

use anyhow::{Context, Result};
use image::RgbaImage;

use crate::Watermarks;

pub fn dir() -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(home).join("SunnyStamp")
    } else if cfg!(target_os = "macos") {
        home().join("Library/Application Support/SunnyStamp")
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("sunnystamp")
    }
}

pub fn white_path() -> PathBuf {
    dir().join("watermark-white.png")
}

pub fn black_path() -> PathBuf {
    dir().join("watermark-black.png")
}

/// True when the user has saved their own watermark.
pub fn has_custom_watermark() -> bool {
    white_path().is_file() && black_path().is_file()
}

/// The user's saved watermark, or the bundled sample if none (or it can't be read).
pub fn watermarks() -> Watermarks {
    if has_custom_watermark() {
        if let Ok(w) = Watermarks::load(Some(&white_path()), Some(&black_path())) {
            return w;
        }
    }
    Watermarks::bundled()
}

pub fn save_watermark(white: &RgbaImage, black: &RgbaImage) -> Result<()> {
    std::fs::create_dir_all(dir()).with_context(|| format!("creating {}", dir().display()))?;
    white.save(white_path()).context("saving white watermark")?;
    black.save(black_path()).context("saving black watermark")?;
    Ok(())
}

/// Go back to the bundled sample.
pub fn clear_watermark() -> Result<()> {
    for p in [white_path(), black_path()] {
        if p.exists() {
            std::fs::remove_file(&p).with_context(|| format!("removing {}", p.display()))?;
        }
    }
    Ok(())
}

fn tutorial_flag() -> PathBuf {
    dir().join("tutorial-done")
}

pub fn tutorial_seen() -> bool {
    tutorial_flag().exists()
}

pub fn set_tutorial_seen() {
    let _ = std::fs::create_dir_all(dir());
    let _ = std::fs::write(tutorial_flag(), b"1");
}
