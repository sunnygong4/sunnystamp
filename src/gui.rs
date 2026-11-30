//! The window: pick or drop a folder, check the preview, press Stamp.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use eframe::egui;

use crate::batch::{self, FileResult, Item, Job, OutMode, Status};
use crate::preview::{self, Preview};
use crate::maker_ui::{self, Background, MakerUi};
use crate::wm::{Ink, Watermarks};
use crate::{ColorMode, Settings, config};

pub fn run(initial: Vec<PathBuf>) -> anyhow::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SunnyStamp")
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([760.0, 520.0])
            .with_drag_and_drop(true)
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon-256.png")).unwrap_or_default()),
        ..Default::default()
    };
    eframe::run_native("SunnyStamp", opts, Box::new(move |_cc| Ok(Box::new(App::new(initial)))))
        .map_err(|e| anyhow!("{e}"))
}

#[derive(Clone, Copy, PartialEq)]
enum OutChoice {
    Subfolder,
    Folder,
    InPlace,
}

enum Msg {
    File(FileResult),
    Done(Result<(), String>),
}

struct Running {
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    total: usize,
    done: usize,
    started: Instant,
}

/// (photo, settings, watermark generation)
type PreviewKey = (PathBuf, Settings, u64);

const GUIDE: [(&str, &str); 5] = [
    (
        "Welcome to SunnyStamp",
        "SunnyStamp puts your signature or logo in the bottom-right corner of every photo in a \
         folder. For each photo it picks black or white, whichever reads better there.\n\n\
         Your originals are never changed unless you choose \"Overwrite originals\".",
    ),
    (
        "1. Set up your watermark",
        "Sign on plain white paper with a dark pen, then scan it or photograph it straight on \
         in even light. A logo image works too, and so does a transparent PNG.\n\n\
         SunnyStamp removes the paper and makes a black and a white version for you. Until you \
         do this, a sample signature is used.",
    ),
    (
        "2. Choose your photos",
        "Click \"Choose folder…\" or drag a folder onto the window. JPEG, PNG and TIFF photos \
         are supported. Tick \"Include subfolders\" to go deeper.",
    ),
    (
        "3. Check the preview",
        "Use ◀ ▶ to flip through your photos. Each one shows the colour SunnyStamp picked and how \
         bright the background is.\n\n\
         Change \"Colour\" to force white or black, and \"Placement\" to change the size and \
         the gaps from the edges.",
    ),
    (
        "4. Stamp",
        "Press \"Stamp\". Copies go to a \"watermarked\" folder next to your photos, or to a \
         folder you choose. Running it again skips photos that are already stamped.\n\n\
         You can reopen this guide any time with the ? button.",
    ),
];

struct App {
    wms: Arc<Watermarks>,
    /// Bumped whenever the watermark changes (invalidates previews and thumbnails).
    wm_gen: u64,
    custom_wm: bool,
    wm_thumbs: Option<(u64, egui::TextureHandle, egui::TextureHandle)>,
    /// Some = the "set up your watermark" screen is open.
    maker: Option<MakerUi>,
    /// Some(step) = the guide is showing.
    guide: Option<usize>,
    settings: Settings,
    auto_threshold: bool,
    threshold: f32,
    inputs: Vec<PathBuf>,
    out_choice: OutChoice,
    out_sub: String,
    out_dir: Option<PathBuf>,
    recursive: bool,
    force: bool,
    items: Vec<Item>,
    scan_error: Option<String>,
    preview_idx: usize,
    preview_tex: Option<(egui::TextureHandle, Ink, f32)>,
    preview_err: Option<String>,
    preview_shown: Option<PreviewKey>,
    preview_rx: Option<(PreviewKey, Receiver<anyhow::Result<Preview>>)>,
    run: Option<Running>,
    results: Vec<FileResult>,
    summary: Option<String>,
}

impl App {
    fn new(initial: Vec<PathBuf>) -> Self {
        let wms = Arc::new(config::watermarks());
        let s = Settings::default();
        let threshold = wms.threshold_level(&s).round();
        let mut app = Self {
            wms,
            wm_gen: 0,
            custom_wm: config::has_custom_watermark(),
            wm_thumbs: None,
            maker: None,
            guide: (!config::tutorial_seen()).then_some(0),
            settings: s,
            auto_threshold: true,
            threshold,
            inputs: Vec::new(),
            out_choice: OutChoice::Subfolder,
            out_sub: batch::DEFAULT_SUBFOLDER.into(),
            out_dir: None,
            recursive: false,
            force: false,
            items: Vec::new(),
            scan_error: None,
            preview_idx: 0,
            preview_tex: None,
            preview_err: None,
            preview_shown: None,
            preview_rx: None,
            run: None,
            results: Vec::new(),
            summary: None,
        };
        if !initial.is_empty() {
            app.set_inputs(initial);
        }
        // Debug/screenshot aid: open the watermark maker on an image straight away.
        if let Some(p) = std::env::var_os("SUNNYSTAMP_DEBUG_MAKER") {
            let mut m = MakerUi::default();
            m.load(PathBuf::from(p));
            app.maker = Some(m);
            app.guide = None;
        }
        app
    }

    fn set_watermarks(&mut self, wms: Watermarks, custom: bool) {
        self.wms = Arc::new(wms);
        self.custom_wm = custom;
        self.wm_gen += 1;
        if self.auto_threshold {
            self.threshold = self.wms.threshold_level(&self.settings).round();
        }
    }

    fn thumbs(&mut self, ctx: &egui::Context) -> (egui::TextureHandle, egui::TextureHandle) {
        if self.wm_thumbs.as_ref().is_none_or(|t| t.0 != self.wm_gen) {
            let mk = |ink: Ink, name: &str| {
                let src = self.wms.source(ink);
                let img = image::RgbaImage::from_raw(src.w, src.h, src.rgba().to_vec()).expect("watermark size");
                let tw = 320u32.min(src.w);
                let th = ((src.h as f32 * tw as f32 / src.w as f32).round() as u32).max(1);
                let t = image::imageops::thumbnail(&img, tw, th);
                let ci = egui::ColorImage::from_rgba_unmultiplied([t.width() as usize, t.height() as usize], t.as_raw());
                ctx.load_texture(name, ci, egui::TextureOptions::LINEAR)
            };
            self.wm_thumbs = Some((self.wm_gen, mk(Ink::White, "wm_white"), mk(Ink::Black, "wm_black")));
        }
        let t = self.wm_thumbs.as_ref().unwrap();
        (t.1.clone(), t.2.clone())
    }

    fn guide_window(&mut self, ctx: &egui::Context) {
        let Some(step) = self.guide else { return };
        let (mut close, mut open_maker, mut next) = (false, false, step);
        let r = egui::Modal::new(egui::Id::unique("sunnystamp-guide")).show(ctx, |ui| {
            ui.set_width(470.0);
            ui.weak(format!("{} of {}", step + 1, GUIDE.len()));
            ui.heading(GUIDE[step].0);
            ui.add_space(6.0);
            ui.label(GUIDE[step].1);
            if step == 1 {
                ui.add_space(8.0);
                if ui.button("Set up my watermark now").clicked() {
                    open_maker = true;
                }
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if step + 1 < GUIDE.len() && ui.button("Skip guide").clicked() {
                    close = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if step + 1 < GUIDE.len() {
                        if ui.button("Next").clicked() {
                            next = step + 1;
                        }
                    } else if ui.button("Get started").clicked() {
                        close = true;
                    }
                    if step > 0 && ui.button("Back").clicked() {
                        next = step - 1;
                    }
                });
            });
        });
        // Only the buttons or Esc close it; a stray click outside shouldn't skip the guide.
        let _ = r;
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            close = true;
        }
        if open_maker {
            close = true;
            self.maker = Some(MakerUi::default());
        }
        if close {
            self.guide = None;
            config::set_tutorial_seen();
        } else {
            self.guide = Some(next);
        }
    }

    fn watermark_section(&mut self, ui: &mut egui::Ui) {
        let busy = self.run.is_some();
        ui.horizontal(|ui| {
            ui.heading("Watermark");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(" ? ").on_hover_text("Show the guide").clicked() {
                    self.guide = Some(0);
                }
            });
        });
        let (w, b) = self.thumbs(&ui.ctx().clone());
        ui.horizontal(|ui| {
            let size = egui::vec2((ui.available_width() - 8.0) / 2.0, 46.0);
            let (r1, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            maker_ui::swatch(ui, r1, &w, Background::Solid(egui::Color32::from_gray(40)));
            let (r2, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            maker_ui::swatch(ui, r2, &b, Background::Solid(egui::Color32::from_gray(235)));
        });
        if self.custom_wm {
            ui.label("Your watermark");
        } else {
            ui.colored_label(ui.visuals().warn_fg_color, "Sample signature: set up your own");
        }
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Set up watermark…")).clicked() {
                self.maker = Some(MakerUi::default());
            }
            if self.custom_wm && ui.add_enabled(!busy, egui::Button::new("Use sample")).clicked() {
                let _ = config::clear_watermark();
                self.set_watermarks(Watermarks::bundled(), false);
            }
        });
    }

    fn job(&self) -> Job {
        Job {
            inputs: self.inputs.clone(),
            out: match self.out_choice {
                OutChoice::Subfolder => OutMode::Subfolder(
                    if self.out_sub.trim().is_empty() { batch::DEFAULT_SUBFOLDER.into() } else { self.out_sub.trim().into() },
                ),
                OutChoice::Folder => match &self.out_dir {
                    Some(d) => OutMode::Dir(d.clone()),
                    None => OutMode::Subfolder(batch::DEFAULT_SUBFOLDER.into()),
                },
                OutChoice::InPlace => OutMode::InPlace,
            },
            recursive: self.recursive,
            force: self.force,
            ..Job::default()
        }
    }

    fn effective_settings(&self) -> Settings {
        let mut s = self.settings.clone();
        s.threshold = if self.auto_threshold { None } else { Some(self.threshold) };
        s
    }

    fn set_inputs(&mut self, inputs: Vec<PathBuf>) {
        self.inputs = inputs;
        self.preview_idx = 0;
        self.results.clear();
        self.summary = None;
        self.rescan();
    }

    fn rescan(&mut self) {
        match batch::collect(&self.job()) {
            Ok(items) => {
                self.items = items;
                self.scan_error = None;
            }
            Err(e) => {
                self.items.clear();
                self.scan_error = Some(format!("{e:#}"));
            }
        }
        if self.preview_idx >= self.items.len() {
            self.preview_idx = 0;
        }
    }

    fn start(&mut self) {
        let job = self.job();
        let s = self.effective_settings();
        let items = self.items.clone();
        let wms = self.wms.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let c2 = cancel.clone();
        let total = items.len();
        std::thread::spawn(move || {
            let txf = std::sync::Mutex::new(tx.clone());
            let r = batch::run(&items, &job, &wms, &s, &c2, &|res| {
                let _ = txf.lock().unwrap().send(Msg::File(res));
            });
            let _ = tx.send(Msg::Done(r.map_err(|e| format!("{e:#}"))));
        });
        self.results.clear();
        self.summary = None;
        self.run = Some(Running { rx, cancel, total, done: 0, started: Instant::now() });
    }

    fn poll_run(&mut self) {
        let Some(run) = &mut self.run else { return };
        let mut finished = None;
        while let Ok(m) = run.rx.try_recv() {
            match m {
                Msg::File(r) => {
                    run.done += 1;
                    self.results.push(r);
                }
                Msg::Done(r) => finished = Some(r),
            }
        }
        if let Some(r) = finished {
            let secs = run.started.elapsed().as_secs_f64();
            let ok = self.results.iter().filter(|r| r.status == Status::Stamped).count();
            let skipped = self.results.iter().filter(|r| r.status == Status::AlreadyStamped).count();
            let failed = self.results.len() - ok - skipped;
            let mb: f64 = self.results.iter().map(|r| r.bytes_in as f64).sum::<f64>() / 1e6;
            let cancelled = run.cancel.load(Ordering::Relaxed);
            let mut s = format!(
                "{}{ok} stamped, {skipped} already stamped, {failed} failed in {secs:.1} s ({:.1} photos/s, {:.0} MB/s)",
                if cancelled { "Cancelled. " } else { "" },
                self.results.len() as f64 / secs.max(1e-3),
                mb / secs.max(1e-3)
            );
            if let Err(e) = r {
                s.push_str(&format!(" | error: {e}"));
            }
            self.summary = Some(s);
            self.run = None;
        }
    }

    fn poll_preview(&mut self, ctx: &egui::Context) {
        let want: Option<PreviewKey> =
            self.items.get(self.preview_idx).map(|it| (it.src.clone(), self.effective_settings(), self.wm_gen));
        if let Some((key, rx)) = &self.preview_rx {
            match rx.try_recv() {
                Ok(res) => {
                    let key = key.clone();
                    self.preview_rx = None;
                    match res {
                        Ok(p) => {
                            let img = egui::ColorImage::from_rgba_unmultiplied([p.w as usize, p.h as usize], &p.rgba);
                            let tex = ctx.load_texture("preview", img, egui::TextureOptions::LINEAR);
                            self.preview_tex = Some((tex, p.ink, p.bg));
                            self.preview_err = None;
                        }
                        Err(e) => {
                            self.preview_tex = None;
                            self.preview_err = Some(format!("{e:#}"));
                        }
                    }
                    self.preview_shown = Some(key);
                }
                Err(_) => return, // still working
            }
        }
        if want.is_none() {
            self.preview_tex = None;
            self.preview_shown = None;
            return;
        }
        if want != self.preview_shown {
            let key = want.unwrap();
            let (tx, rx) = channel();
            let (path, s, wms) = (key.0.clone(), key.1.clone(), self.wms.clone());
            let ctx2 = ctx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(preview::render(&path, &wms, &s, 1400));
                ctx2.request_repaint();
            });
            self.preview_rx = Some((key, rx));
        }
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        let busy = self.run.is_some();
        ui.add_space(6.0);
        self.watermark_section(ui);
        ui.separator();
        ui.heading("Photos");
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Choose folder…")).clicked() {
                if let Some(d) = rfd::FileDialog::new().pick_folder() {
                    self.set_inputs(vec![d]);
                }
            }
            if ui.add_enabled(!busy, egui::Button::new("Files…")).clicked() {
                if let Some(f) = rfd::FileDialog::new()
                    .add_filter("Images", &["jpg", "jpeg", "png", "tif", "tiff"])
                    .pick_files()
                {
                    self.set_inputs(f);
                }
            }
        });
        match self.inputs.as_slice() {
            [] => ui.weak("…or drop a folder onto this window"),
            [one] => ui.label(one.display().to_string()),
            many => ui.label(format!("{} items", many.len())),
        };
        if let Some(e) = &self.scan_error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        } else if !self.inputs.is_empty() {
            ui.label(format!("{} photo(s) found", self.items.len()));
        }
        let mut rescan = false;
        rescan |= ui.add_enabled(!busy, egui::Checkbox::new(&mut self.recursive, "Include subfolders")).changed();

        ui.separator();
        ui.heading("Save to");
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal(|ui| {
                rescan |= ui.radio_value(&mut self.out_choice, OutChoice::Subfolder, "Subfolder").changed();
                rescan |= ui
                    .add_enabled(
                        self.out_choice == OutChoice::Subfolder,
                        egui::TextEdit::singleline(&mut self.out_sub).desired_width(120.0),
                    )
                    .lost_focus();
            });
            ui.horizontal(|ui| {
                rescan |= ui.radio_value(&mut self.out_choice, OutChoice::Folder, "Folder").changed();
                if ui.button("Choose…").clicked() {
                    if let Some(d) = rfd::FileDialog::new().pick_folder() {
                        self.out_dir = Some(d);
                        self.out_choice = OutChoice::Folder;
                        rescan = true;
                    }
                }
            });
            if let (OutChoice::Folder, Some(d)) = (self.out_choice, &self.out_dir) {
                ui.small(d.display().to_string());
            }
            rescan |= ui.radio_value(&mut self.out_choice, OutChoice::InPlace, "Overwrite originals").changed();
            if self.out_choice == OutChoice::InPlace {
                ui.colored_label(ui.visuals().warn_fg_color, "Originals are replaced.");
            }
        });

        ui.separator();
        ui.heading("Colour");
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.settings.color, ColorMode::Auto, "Auto");
            ui.radio_value(&mut self.settings.color, ColorMode::White, "White");
            ui.radio_value(&mut self.settings.color, ColorMode::Black, "Black");
        });
        if self.settings.color == ColorMode::Auto {
            ui.checkbox(&mut self.auto_threshold, "Equal-contrast cut-off");
            ui.add_enabled(
                !self.auto_threshold,
                egui::Slider::new(&mut self.threshold, 0.0..=255.0).step_by(1.0).text("black above"),
            );
        }

        ui.separator();
        ui.heading("Placement");
        ui.small("% of the photo's short edge");
        egui::Grid::new("place").num_columns(2).show(ui, |ui| {
            ui.label("Size");
            ui.add(egui::DragValue::new(&mut self.settings.size_pct).range(1.0..=80.0).speed(0.05).suffix(" %"));
            ui.end_row();
            ui.label("Right gap");
            ui.add(egui::DragValue::new(&mut self.settings.inset_x_pct).range(-5.0..=50.0).speed(0.01).suffix(" %"));
            ui.end_row();
            ui.label("Bottom gap");
            ui.add(egui::DragValue::new(&mut self.settings.inset_y_pct).range(-5.0..=50.0).speed(0.01).suffix(" %"));
            ui.end_row();
        });
        if ui.button("Lightroom defaults").clicked() {
            let c = self.settings.color;
            self.settings = Settings { color: c, ..Settings::default() };
        }
        ui.add_enabled(!busy, egui::Checkbox::new(&mut self.force, "Re-stamp already stamped photos"))
            .on_hover_text("Photos stamped by SunnyStamp are skipped unless this is on.");
        ui.add_enabled(!busy, egui::Checkbox::new(&mut self.settings.exact, "Exact mode (about 3x slower)"))
            .on_hover_text(
                "Re-encode with libjpeg every time. The default fast path reuses each file's \
                 compression tables and may shift a few pixels under the signature by 1-2 levels.",
            );

        if rescan {
            self.rescan();
        }

        ui.separator();
        ui.add_space(4.0);
        if let Some(run) = &self.run {
            let f = run.done as f32 / run.total.max(1) as f32;
            ui.add(egui::ProgressBar::new(f).text(format!("{} / {}", run.done, run.total)));
            if ui.button("Cancel").clicked() {
                run.cancel.store(true, Ordering::Relaxed);
            }
        } else {
            let n = self.items.len();
            let btn = egui::Button::new(egui::RichText::new(format!("Stamp {n} photo{}", if n == 1 { "" } else { "s" })).size(17.0))
                .min_size(egui::vec2(ui.available_width(), 34.0));
            if ui.add_enabled(n > 0, btn).clicked() {
                self.start();
            }
        }
        if let Some(s) = &self.summary {
            ui.label(s);
        }
    }

    fn results_panel(&self, ui: &mut egui::Ui) {
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 2.0;
        egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show_rows(
            ui,
            row_h,
            self.results.len(),
            |ui, range| {
                for r in &self.results[range] {
                    let name = r.src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    match &r.status {
                        Status::Stamped => {
                            ui.label(format!(
                                "{:<6} bg {:>3.0}   {:>6.0} ms   {}",
                                r.ink.map(|i| i.name()).unwrap_or("?"),
                                r.bg.unwrap_or(0.0),
                                r.ms,
                                name
                            ));
                        }
                        Status::AlreadyStamped => {
                            ui.weak(format!("already stamped   {name}"));
                        }
                        Status::Failed(e) => {
                            ui.colored_label(ui.visuals().error_fg_color, format!("FAILED  {name}: {e}"));
                        }
                    }
                }
            },
        );
    }

    fn preview_panel(&mut self, ui: &mut egui::Ui) {
        let n = self.items.len();
        ui.horizontal(|ui| {
            if ui.add_enabled(self.preview_idx > 0, egui::Button::new("◀")).clicked() {
                self.preview_idx -= 1;
            }
            if ui.add_enabled(self.preview_idx + 1 < n, egui::Button::new("▶")).clicked() {
                self.preview_idx += 1;
            }
            if let Some(it) = self.items.get(self.preview_idx) {
                let name = it.src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                ui.label(format!("{} / {}  {}", self.preview_idx + 1, n, name));
                if let Some((_, ink, bg)) = &self.preview_tex {
                    ui.separator();
                    ui.label(format!("{} ink (background {:.0})", ink.name(), bg));
                }
                if self.preview_rx.is_some() {
                    ui.spinner();
                }
            }
        });
        ui.separator();
        if let Some(e) = &self.preview_err {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        if let Some((tex, _, _)) = &self.preview_tex {
            let avail = ui.available_size();
            let [w, h] = tex.size().map(|v| v as f32);
            let k = (avail.x / w).min(avail.y / h).min(1.0);
            ui.centered_and_justified(|ui| {
                ui.add(egui::Image::new((tex.id(), egui::vec2(w * k, h * k))));
            });
        } else if self.items.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(egui::RichText::new("Drop a folder of photos here").size(22.0).weak());
            });
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let dropped: Vec<PathBuf> =
            ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());

        if let Some(maker) = &mut self.maker {
            if let Some(p) = dropped.into_iter().find(|p| p.is_file()) {
                maker.load(p);
            }
            match maker.ui(ui) {
                maker_ui::Outcome::Stay => {}
                maker_ui::Outcome::Cancel => self.maker = None,
                maker_ui::Outcome::Use { white, black } => {
                    let saved = config::save_watermark(&white, &black);
                    self.set_watermarks(Watermarks::from_images(white, black), saved.is_ok());
                    if let Err(e) = saved {
                        self.summary = Some(format!("Watermark in use but not saved: {e:#}"));
                    }
                    self.maker = None;
                }
            }
            self.guide_window(&ctx);
            return;
        }

        if !dropped.is_empty() && self.run.is_none() {
            self.set_inputs(dropped);
        }
        self.poll_run();
        self.poll_preview(&ctx);
        if self.run.is_some() {
            ctx.request_repaint_after(Duration::from_millis(60));
        }

        egui::Panel::left("settings").resizable(false).exact_size(290.0).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| self.settings_panel(ui));
        });
        if !self.results.is_empty() {
            egui::Panel::bottom("results").resizable(true).default_size(170.0).show(ui, |ui| {
                ui.add_space(4.0);
                self.results_panel(ui);
            });
        }
        egui::CentralPanel::default().show(ui, |ui| self.preview_panel(ui));
        self.guide_window(&ctx);
    }
}
