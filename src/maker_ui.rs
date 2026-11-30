//! "Set up your watermark" screen: open a signature/logo image, tune, preview, save.

use std::path::PathBuf;

use eframe::egui;
use image::{DynamicImage, RgbaImage};

use crate::maker::{self, MakerOptions};

pub const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "tif", "tiff", "webp", "bmp"];

pub enum Outcome {
    Stay,
    Cancel,
    Use { white: RgbaImage, black: RgbaImage },
}

#[derive(Default)]
pub struct MakerUi {
    path: Option<PathBuf>,
    full: Option<DynamicImage>,
    small: Option<DynamicImage>,
    opts: MakerOptions,
    /// 0 = detect, 1 = dark ink on light, 2 = light ink on dark
    ink_choice: u8,
    made_for: Option<MakerOptions>,
    tex: Option<(egui::TextureHandle, egui::TextureHandle)>,
    used_alpha: bool,
    detected: String,
    err: Option<String>,
    note: Option<String>,
}

fn texture(ctx: &egui::Context, name: &str, img: &RgbaImage) -> egui::TextureHandle {
    let ci = egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw());
    ctx.load_texture(name, ci, egui::TextureOptions::LINEAR)
}

/// Paint `tex` centred in `rect` (keeping its aspect) over a background.
pub fn swatch(ui: &egui::Ui, rect: egui::Rect, tex: &egui::TextureHandle, bg: Background) {
    let p = ui.painter();
    match bg {
        Background::Solid(c) => {
            p.rect_filled(rect, 4.0, c);
        }
        Background::Checker(a, b) => {
            p.rect_filled(rect, 4.0, a);
            let s = 10.0;
            let (nx, ny) = ((rect.width() / s).ceil() as i32, (rect.height() / s).ceil() as i32);
            for j in 0..ny {
                for i in 0..nx {
                    if (i + j) % 2 == 1 {
                        let r = egui::Rect::from_min_size(rect.min + egui::vec2(i as f32 * s, j as f32 * s), egui::vec2(s, s))
                            .intersect(rect);
                        p.rect_filled(r, 0.0, b);
                    }
                }
            }
        }
    }
    let [w, h] = tex.size().map(|v| v as f32);
    let inner = rect.shrink(rect.width().min(rect.height()) * 0.08);
    let k = (inner.width() / w).min(inner.height() / h);
    let r = egui::Rect::from_center_size(inner.center(), egui::vec2(w * k, h * k));
    p.image(tex.id(), r, egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), egui::Color32::WHITE);
}

#[derive(Clone, Copy)]
pub enum Background {
    Solid(egui::Color32),
    Checker(egui::Color32, egui::Color32),
}

impl MakerUi {
    pub fn load(&mut self, path: PathBuf) {
        match image::open(&path) {
            Ok(img) => {
                self.small = Some(maker::preview_source(&img, 1200));
                self.full = Some(img);
                self.path = Some(path);
                self.made_for = None;
                self.err = None;
                self.note = None;
            }
            Err(e) => self.err = Some(format!("Couldn't open {}: {e}", path.display())),
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        let Some(small) = &self.small else { return };
        self.opts.light_ink = match self.ink_choice {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        };
        if self.made_for.as_ref() == Some(&self.opts) {
            return;
        }
        self.made_for = Some(self.opts.clone());
        match maker::make(small, &self.opts) {
            Ok(m) => {
                self.used_alpha = m.used_alpha;
                self.detected = match (m.used_alpha, m.light_ink) {
                    (true, false) => "Transparent image with dark artwork: the white version was made from it.",
                    (true, true) => "Transparent image with light artwork: the black version was made from it.",
                    (false, false) => "Dark ink on a light background: the background was removed.",
                    (false, true) => "Light ink on a dark background: the background was removed.",
                }
                .to_string();
                self.tex = Some((texture(ctx, "maker_black", &m.black), texture(ctx, "maker_white", &m.white)));
                self.err = None;
            }
            Err(e) => {
                self.tex = None;
                self.err = Some(format!("{e:#}"));
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) -> Outcome {
        self.refresh(&ui.ctx().clone());
        let mut out = Outcome::Stay;
        egui::Panel::left("maker_controls").resizable(false).exact_size(310.0).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| out = self.controls(ui));
        });
        egui::CentralPanel::default().show(ui, |ui| self.previews(ui));
        out
    }

    fn controls(&mut self, ui: &mut egui::Ui) -> Outcome {
        let mut out = Outcome::Stay;
        ui.add_space(6.0);
        ui.heading("Your watermark");
        ui.add_space(4.0);
        ui.label(
            "Sign on plain white paper with a dark pen, then scan it or take a straight-on photo \
             in even light. A logo works too, and so does a PNG that is already transparent.",
        );
        ui.add_space(2.0);
        ui.weak("SunnyStamp removes the background and makes a black and a white version.");
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("Open image…").clicked() {
                if let Some(p) = rfd::FileDialog::new().add_filter("Images", IMAGE_EXTS).pick_file() {
                    self.load(p);
                }
            }
            ui.weak("or drop one here");
        });
        if let Some(p) = &self.path {
            ui.label(p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
        }
        if !self.detected.is_empty() && self.small.is_some() {
            ui.small(&self.detected);
        }
        if let Some(e) = &self.err {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }

        if self.small.is_some() {
            ui.separator();
            if !self.used_alpha {
                ui.label("Ink");
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.ink_choice, 0, "Detect");
                    ui.radio_value(&mut self.ink_choice, 1, "Dark on light");
                    ui.radio_value(&mut self.ink_choice, 2, "Light on dark");
                });
                ui.add(egui::Slider::new(&mut self.opts.cleanup, 0.0..=1.0).text("Remove background").show_value(false))
                    .on_hover_text("Raise it if paper texture, shadows or specks show up. Lower it if thin strokes break up.");
                ui.add(egui::Slider::new(&mut self.opts.strength, 0.0..=1.0).text("Boldness").show_value(false))
                    .on_hover_text("Middle keeps the pen's natural softness.");
                ui.checkbox(&mut self.opts.even_lighting, "Even out lighting")
                    .on_hover_text("Helps with phone photos that are darker on one side.");
            }
            ui.add(egui::Slider::new(&mut self.opts.margin_pct, 0.0..=15.0).text("Margin %"))
                .on_hover_text("Empty space kept around the artwork. Size and gaps in the main window include it.");
            ui.separator();
            let ready = self.tex.is_some();
            let big = egui::Button::new(egui::RichText::new("Use as my watermark").size(16.0))
                .min_size(egui::vec2(ui.available_width(), 32.0));
            if ui.add_enabled(ready, big).clicked() {
                match maker::make(self.full.as_ref().unwrap(), &self.opts) {
                    Ok(m) => out = Outcome::Use { white: m.white, black: m.black },
                    Err(e) => self.err = Some(format!("{e:#}")),
                }
            }
            if ui.add_enabled(ready, egui::Button::new("Save PNG files…")).on_hover_text("Keep a copy of both versions").clicked() {
                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                    let stem = self
                        .path
                        .as_ref()
                        .and_then(|p| p.file_stem())
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "watermark".into());
                    let res = maker::make(self.full.as_ref().unwrap(), &self.opts).and_then(|m| {
                        let (b, w) = (dir.join(format!("{stem}-black.png")), dir.join(format!("{stem}-white.png")));
                        m.black.save(&b)?;
                        m.white.save(&w)?;
                        Ok(format!("Saved {} and {}", b.display(), w.display()))
                    });
                    match res {
                        Ok(n) => self.note = Some(n),
                        Err(e) => self.err = Some(format!("{e:#}")),
                    }
                }
            }
            if let Some(n) = &self.note {
                ui.small(n);
            }
        }
        ui.add_space(6.0);
        if ui.button("Cancel").clicked() {
            out = Outcome::Cancel;
        }
        out
    }

    fn previews(&self, ui: &mut egui::Ui) {
        let Some((black, white)) = &self.tex else {
            ui.centered_and_justified(|ui| {
                ui.label(egui::RichText::new("Open or drop a signature or logo image").size(20.0).weak());
            });
            return;
        };
        ui.add_space(4.0);
        ui.label("Preview: the black version is used on bright photos, the white one on dark photos.");
        ui.add_space(6.0);
        let cells: [(&str, &egui::TextureHandle, Background); 4] = [
            ("Black, on white", black, Background::Solid(egui::Color32::WHITE)),
            ("Black, transparent", black, Background::Checker(egui::Color32::from_gray(250), egui::Color32::from_gray(205))),
            ("White, on black", white, Background::Solid(egui::Color32::from_gray(12))),
            ("White, transparent", white, Background::Checker(egui::Color32::from_gray(70), egui::Color32::from_gray(40))),
        ];
        let avail = ui.available_size();
        let cw = (avail.x - 12.0) / 2.0;
        let ch = ((avail.y - 60.0) / 2.0).min(cw * 0.6).max(60.0);
        egui::Grid::new("maker_grid").spacing([12.0, 6.0]).show(ui, |ui| {
            for row in 0..2 {
                for (label, _, _) in &cells[row * 2..row * 2 + 2] {
                    ui.label(*label);
                }
                ui.end_row();
                for (_, tex, bg) in &cells[row * 2..row * 2 + 2] {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(cw, ch), egui::Sense::hover());
                    swatch(ui, rect, tex, *bg);
                }
                ui.end_row();
            }
        });
    }
}
