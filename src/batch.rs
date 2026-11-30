//! Folder scanning and the parallel stamping loop.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use rayon::prelude::*;

use crate::wm::{Ink, Watermarks};
use crate::{Settings, generic, jpeg};

pub const DEFAULT_SUBFOLDER: &str = "watermarked";

#[derive(Clone, Debug, PartialEq)]
pub enum OutMode {
    /// A subfolder (e.g. `watermarked`) next to the photos.
    Subfolder(String),
    /// One folder for everything (sub-folder structure is kept when recursing).
    Dir(PathBuf),
    /// Overwrite the originals (written to a temp file, then renamed over).
    InPlace,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub inputs: Vec<PathBuf>,
    pub out: OutMode,
    pub recursive: bool,
    /// Re-stamp files that already carry the SunnyStamp tag.
    pub force: bool,
    /// Decide and report only; write nothing.
    pub dry_run: bool,
    /// Worker threads, 0 = one per CPU.
    pub threads: usize,
    /// Memory budget for files in flight (a huge file still runs, alone).
    pub max_mem_mb: u64,
}

impl Default for Job {
    fn default() -> Self {
        Self {
            inputs: Vec::new(),
            out: OutMode::Subfolder(DEFAULT_SUBFOLDER.into()),
            recursive: false,
            force: false,
            dry_run: false,
            threads: 0,
            max_mem_mb: 4096,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Stamped,
    AlreadyStamped,
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct FileResult {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub status: Status,
    pub ink: Option<Ink>,
    pub bg: Option<f32>,
    pub ms: f64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// Share of the image's DCT blocks that were re-encoded (JPEG only).
    pub changed_frac: Option<f32>,
}

pub fn is_supported(p: &Path) -> bool {
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(ext.as_str(), "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "tif" | "tiff")
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Expand the inputs (files and/or folders) into source -> destination pairs.
pub fn collect(job: &Job) -> Result<Vec<Item>> {
    let out_root = |base: &Path| -> PathBuf {
        match &job.out {
            OutMode::Subfolder(n) => base.join(n),
            OutMode::Dir(d) => d.clone(),
            OutMode::InPlace => base.to_path_buf(),
        }
    };
    let mut items = Vec::new();
    for input in &job.inputs {
        if input.is_file() {
            if !is_supported(input) {
                continue;
            }
            let base = input.parent().unwrap_or(Path::new("."));
            let dst = match job.out {
                OutMode::InPlace => input.clone(),
                _ => out_root(base).join(input.file_name().unwrap()),
            };
            let size = fs::metadata(input).map(|m| m.len()).unwrap_or(0);
            items.push(Item { src: input.clone(), dst, size });
        } else if input.is_dir() {
            let root = out_root(input);
            let skip_name = match &job.out {
                OutMode::Subfolder(n) => Some(n.clone()),
                _ => None,
            };
            let excl_root = !matches!(job.out, OutMode::InPlace) && !same_path(&root, input);
            let walker = walkdir::WalkDir::new(input)
                .max_depth(if job.recursive { usize::MAX } else { 1 })
                .sort_by_file_name()
                .into_iter()
                .filter_entry(|e| {
                    if e.depth() == 0 || !e.file_type().is_dir() {
                        return true;
                    }
                    if skip_name.as_deref().is_some_and(|n| e.file_name() == n) {
                        return false;
                    }
                    !(excl_root && same_path(e.path(), &root))
                });
            for e in walker.filter_map(|e| e.ok()) {
                if !e.file_type().is_file() || !is_supported(e.path()) {
                    continue;
                }
                let name = e.file_name().to_string_lossy();
                if name.starts_with("._") || name.ends_with(".sunnystamp-tmp") {
                    continue;
                }
                let src = e.path().to_path_buf();
                let dst = match job.out {
                    OutMode::InPlace => src.clone(),
                    _ => root.join(src.strip_prefix(input).unwrap_or(Path::new(e.file_name()))),
                };
                let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                items.push(Item { src, dst, size });
            }
        } else {
            bail!("not found: {}", input.display());
        }
    }
    Ok(items)
}

struct Budget {
    total: u64,
    used: Mutex<u64>,
    cv: Condvar,
}

struct Lease<'a> {
    b: &'a Budget,
    n: u64,
}

impl Budget {
    fn acquire(&self, n: u64) -> Lease<'_> {
        let n = n.min(self.total);
        let mut u = self.used.lock().unwrap();
        while *u > 0 && *u + n > self.total {
            u = self.cv.wait(u).unwrap();
        }
        *u += n;
        Lease { b: self, n }
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        *self.b.used.lock().unwrap() -= self.n;
        self.b.cv.notify_all();
    }
}

fn write_atomic(dst: &Path, data: &[u8], mtime: Option<std::time::SystemTime>) -> Result<()> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p).with_context(|| format!("creating {}", p.display()))?;
    }
    let mut tmp = dst.as_os_str().to_owned();
    tmp.push(".sunnystamp-tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, data).with_context(|| format!("writing {}", tmp.display()))?;
    if let Some(t) = mtime {
        if let Ok(f) = fs::OpenOptions::new().write(true).open(&tmp) {
            let _ = f.set_modified(t);
        }
    }
    fs::rename(&tmp, dst).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(())
}

fn process(it: &Item, job: &Job, wms: &Watermarks, s: &Settings, budget: &Budget) -> FileResult {
    let t = Instant::now();
    let mut r = FileResult {
        src: it.src.clone(),
        dst: it.dst.clone(),
        status: Status::Stamped,
        ink: None,
        bg: None,
        ms: 0.0,
        bytes_in: it.size,
        bytes_out: 0,
        changed_frac: None,
    };
    let res: Result<Option<(Vec<u8>, Ink, f32, Option<f32>)>> = (|| {
        let bytes = fs::read(&it.src).with_context(|| format!("reading {}", it.src.display()))?;
        r.bytes_in = bytes.len() as u64;
        if bytes.starts_with(&[0xFF, 0xD8]) {
            let est = jpeg::estimate_mem(&bytes).unwrap_or(bytes.len() as u64 * 12);
            let _lease = budget.acquire(est);
            match jpeg::stamp(&bytes, wms, s, job.force)? {
                jpeg::Outcome::AlreadyStamped => Ok(None),
                jpeg::Outcome::Stamped(st) => {
                    let frac = st.blocks_changed as f32 / st.blocks_total.max(1) as f32;
                    Ok(Some((st.data, st.ink, st.bg, Some(frac))))
                }
            }
        } else {
            let _lease = budget.acquire(bytes.len() as u64 * 16);
            let st = generic::stamp(&bytes, wms, s)?;
            Ok(Some((st.data, st.ink, st.bg, None)))
        }
    })();
    match res {
        Ok(None) => r.status = Status::AlreadyStamped,
        Ok(Some((data, ink, bg, frac))) => {
            r.ink = Some(ink);
            r.bg = Some(bg);
            r.changed_frac = frac;
            r.bytes_out = data.len() as u64;
            if !job.dry_run {
                let mtime = fs::metadata(&it.src).and_then(|m| m.modified()).ok();
                if let Err(e) = write_atomic(&it.dst, &data, mtime) {
                    r.status = Status::Failed(format!("{e:#}"));
                }
            }
        }
        Err(e) => r.status = Status::Failed(format!("{e:#}")),
    }
    r.ms = t.elapsed().as_secs_f64() * 1000.0;
    r
}

/// Stamp every item in parallel. `on_result` is called (from worker threads) per file.
/// Setting `cancel` stops picking up new files; files already in flight finish.
pub fn run(
    items: &[Item],
    job: &Job,
    wms: &Watermarks,
    s: &Settings,
    cancel: &AtomicBool,
    on_result: &(dyn Fn(FileResult) + Sync),
) -> Result<()> {
    let budget = Budget { total: job.max_mem_mb.max(256) * 1024 * 1024, used: Mutex::new(0), cv: Condvar::new() };
    let pool = rayon::ThreadPoolBuilder::new().num_threads(job.threads).build()?;
    // Biggest files first keeps every core busy until the end.
    let mut order: Vec<&Item> = items.iter().collect();
    order.sort_by(|a, b| b.size.cmp(&a.size));
    pool.install(|| {
        order.par_iter().with_max_len(1).for_each(|it| {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            on_result(process(it, job, wms, s, &budget));
        })
    });
    Ok(())
}
