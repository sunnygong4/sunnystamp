use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::Instant;

use clap::Parser;
use sunnystamp::batch::{self, Job, OutMode, Status};
use anyhow::Context;
use sunnystamp::{ColorMode, Settings, Watermarks, config, maker};

/// Stamp your signature into the bottom-right corner of photos, choosing black or white
/// automatically. Run with no arguments to open the window.
#[derive(Parser)]
#[command(name = "sunnystamp", version)]
struct Cli {
    /// Folders and/or image files (JPEG, PNG, TIFF).
    inputs: Vec<PathBuf>,

    /// Output folder. Default: a "watermarked" subfolder next to the photos.
    #[arg(short, long, conflicts_with = "in_place")]
    out: Option<PathBuf>,

    /// Name of the output subfolder when --out is not given.
    #[arg(long, default_value = batch::DEFAULT_SUBFOLDER)]
    subfolder: String,

    /// Overwrite the original files.
    #[arg(long)]
    in_place: bool,

    /// Watermark colour.
    #[arg(short, long, value_enum, default_value_t = ColorMode::Auto)]
    color: ColorMode,

    /// Background grey level (0-255) above which black is used.
    /// Default: where white and black ink have equal contrast (~119).
    #[arg(short, long)]
    threshold: Option<f32>,

    /// Watermark width, % of the short edge (whole PNG canvas).
    #[arg(long, default_value_t = Settings::LIGHTROOM_SIZE)]
    size: f32,

    /// Gap to the right edge, % of the short edge.
    #[arg(long, default_value_t = Settings::LIGHTROOM_INSET_X, allow_negative_numbers = true)]
    inset_x: f32,

    /// Gap to the bottom edge, % of the short edge.
    #[arg(long, default_value_t = Settings::LIGHTROOM_INSET_Y, allow_negative_numbers = true)]
    inset_y: f32,

    /// Bit-exact mode: always re-encode with libjpeg (slower). The default fast path may
    /// nudge a few coefficients under the signature to reuse the file's Huffman tables.
    #[arg(long)]
    exact: bool,

    /// White watermark PNG for this run (default: your saved watermark). If only one of
    /// --white/--black is given, the other colour is made from it.
    #[arg(long)]
    white: Option<PathBuf>,

    /// Black watermark PNG for this run (default: your saved watermark).
    #[arg(long)]
    black: Option<PathBuf>,

    /// Turn an image (signature on white paper, a logo, or a transparent PNG) into
    /// <name>-black.png and <name>-white.png (in --out, or next to the image), then exit.
    #[arg(long, value_name = "IMAGE")]
    make_watermark: Option<PathBuf>,

    /// Like --make-watermark, but save the result as your default watermark.
    #[arg(long, value_name = "IMAGE")]
    set_watermark: Option<PathBuf>,

    /// Forget your saved watermark and go back to the built-in sample.
    #[arg(long)]
    reset_watermark: bool,

    /// Watermark maker: how much faint grey (paper texture, shadows) to remove, 0-1.
    #[arg(long, default_value_t = 0.3)]
    cleanup: f32,

    /// Watermark maker: stroke boldness, 0-1 (0.5 = as drawn).
    #[arg(long, default_value_t = 0.5)]
    strength: f32,

    /// Also process subfolders.
    #[arg(short, long)]
    recursive: bool,

    /// Worker threads (0 = one per CPU).
    #[arg(short = 'j', long, default_value_t = 0)]
    jobs: usize,

    /// Re-stamp photos that already carry a SunnyStamp watermark.
    #[arg(long)]
    force: bool,

    /// Show what would happen (colour per photo) without writing anything.
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Memory budget in MB for photos being processed at once.
    #[arg(long, default_value_t = 4096)]
    max_mem: u64,

    /// Only print failures and the summary.
    #[arg(short, long)]
    quiet: bool,

    /// Open the window (with these inputs pre-loaded).
    #[arg(long)]
    gui: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.make_watermark.is_some() || cli.set_watermark.is_some() || cli.reset_watermark {
        return match watermark_tools(&cli) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    if cli.inputs.is_empty() || cli.gui {
        return match sunnystamp::gui::run(cli.inputs) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e:#}");
                ExitCode::FAILURE
            }
        };
    }
    match run(cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn make_pair(path: &std::path::Path, cli: &Cli) -> anyhow::Result<maker::Made> {
    let img = image::open(path).with_context(|| format!("opening {}", path.display()))?;
    let o = maker::MakerOptions { cleanup: cli.cleanup, strength: cli.strength, ..Default::default() };
    maker::make(&img, &o)
}

fn watermark_tools(cli: &Cli) -> anyhow::Result<()> {
    if cli.reset_watermark {
        config::clear_watermark()?;
        eprintln!("Saved watermark removed; the built-in sample will be used.");
    }
    if let Some(p) = &cli.make_watermark {
        let m = make_pair(p, cli)?;
        let dir = cli.out.clone().unwrap_or_else(|| p.parent().unwrap_or(std::path::Path::new(".")).to_path_buf());
        std::fs::create_dir_all(&dir)?;
        let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "watermark".into());
        let (b, w) = (dir.join(format!("{stem}-black.png")), dir.join(format!("{stem}-white.png")));
        m.black.save(&b)?;
        m.white.save(&w)?;
        eprintln!("Wrote {} and {} ({}x{})", b.display(), w.display(), m.black.width(), m.black.height());
    }
    if let Some(p) = &cli.set_watermark {
        let m = make_pair(p, cli)?;
        config::save_watermark(&m.white, &m.black)?;
        eprintln!("Saved as your watermark in {}", config::dir().display());
    }
    Ok(())
}

fn run(cli: Cli) -> anyhow::Result<bool> {
    let wms = match (&cli.white, &cli.black) {
        (None, None) => config::watermarks(),
        (Some(w), Some(b)) => Watermarks::load(Some(w), Some(b))?,
        (Some(one), None) | (None, Some(one)) => {
            let m = make_pair(one, &cli)?;
            Watermarks::from_images(m.white, m.black)
        }
    };
    let s = Settings {
        size_pct: cli.size,
        inset_x_pct: cli.inset_x,
        inset_y_pct: cli.inset_y,
        color: cli.color,
        threshold: cli.threshold,
        exact: cli.exact,
    };
    let job = Job {
        inputs: cli.inputs,
        out: if cli.in_place {
            OutMode::InPlace
        } else if let Some(d) = cli.out {
            OutMode::Dir(d)
        } else {
            OutMode::Subfolder(cli.subfolder)
        },
        recursive: cli.recursive,
        force: cli.force,
        dry_run: cli.dry_run,
        threads: cli.jobs,
        max_mem_mb: cli.max_mem,
    };
    let items = batch::collect(&job)?;
    if items.is_empty() {
        eprintln!("No JPEG/PNG/TIFF files found.");
        return Ok(true);
    }
    if !cli.quiet {
        let t = match s.threshold {
            Some(t) => format!("{t:.0}"),
            None => format!("{:.0} (equal contrast)", wms.threshold_level(&s)),
        };
        eprintln!("{} photo(s), colour {:?}, cut-off {t}{}", items.len(), s.color, if job.dry_run { ", dry run" } else { "" });
    }

    let start = Instant::now();
    let stats = Mutex::new((0usize, 0usize, 0usize, 0u64)); // ok, skipped, failed, bytes
    let total = items.len();
    let quiet = cli.quiet;
    batch::run(&items, &job, &wms, &s, &AtomicBool::new(false), &|r| {
        let mut st = stats.lock().unwrap();
        st.3 += r.bytes_in;
        let name = r.src.display();
        let line = match &r.status {
            Status::Stamped => {
                st.0 += 1;
                (!quiet).then(|| {
                    format!(
                        "{:<5}  bg {:>3.0}  {:>6.0} ms  {}",
                        r.ink.map(|i| i.name()).unwrap_or("?"),
                        r.bg.unwrap_or(0.0),
                        r.ms,
                        name
                    )
                })
            }
            Status::AlreadyStamped => {
                st.1 += 1;
                (!quiet).then(|| format!("skip   already stamped    {name}"))
            }
            Status::Failed(e) => {
                st.2 += 1;
                Some(format!("FAIL   {name}: {e}"))
            }
        };
        if let Some(l) = line {
            let done = st.0 + st.1 + st.2;
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "[{done:>4}/{total}] {l}");
        }
    })?;
    let secs = start.elapsed().as_secs_f64();
    let (ok, skipped, failed, bytes) = *stats.lock().unwrap();
    eprintln!(
        "Done: {ok} stamped, {skipped} already stamped, {failed} failed in {secs:.2} s ({:.1} photos/s, {:.0} MB/s read)",
        total as f64 / secs.max(1e-6),
        bytes as f64 / 1e6 / secs.max(1e-6)
    );
    Ok(failed == 0)
}
