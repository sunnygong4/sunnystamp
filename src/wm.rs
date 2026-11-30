//! Watermark sources, scaling, placement (incl. EXIF orientation) and the colour decision.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use fast_image_resize as fr;

use crate::{ColorMode, Settings};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ink {
    White,
    Black,
}

impl Ink {
    pub fn name(self) -> &'static str {
        match self {
            Ink::White => "white",
            Ink::Black => "black",
        }
    }
}

/// sRGB level (0-255) -> linear light (0-1).
pub fn srgb_to_lin(v: f32) -> f32 {
    static LUT: OnceLock<[f32; 256]> = OnceLock::new();
    let lut = LUT.get_or_init(|| {
        let mut t = [0f32; 256];
        for (i, o) in t.iter_mut().enumerate() {
            let c = i as f32 / 255.0;
            *o = if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
        }
        t
    });
    lut[v.clamp(0.0, 255.0).round() as usize]
}

/// Linear light (0-1) -> sRGB level (0-255).
pub fn lin_to_srgb(l: f32) -> f32 {
    let l = l.clamp(0.0, 1.0);
    let c = if l <= 0.0031308 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
    c * 255.0
}

/// A watermark PNG held in memory (straight RGBA8).
pub struct InkSource {
    pub w: u32,
    pub h: u32,
    rgba: Vec<u8>,
    /// Alpha-weighted linear luminance of the ink, used for the equal-contrast threshold.
    pub mean_lin: f32,
    /// Half- and quarter-size copies, built on first use, so typical targets (~1/4 of the
    /// source) resize from a source only ~2x larger instead of ~4x.
    mips: [OnceLock<(u32, u32, Vec<u8>)>; 2],
}

impl InkSource {
    pub fn from_png_bytes(bytes: &[u8]) -> Result<Self> {
        let img = image::load_from_memory(bytes).context("decoding watermark PNG")?;
        Ok(Self::from_rgba(img.to_rgba8()))
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let img = image::open(path).with_context(|| format!("opening watermark {}", path.display()))?;
        Ok(Self::from_rgba(img.to_rgba8()))
    }

    pub fn from_rgba(img: image::RgbaImage) -> Self {
        let (w, h) = img.dimensions();
        let rgba = img.into_raw();
        let (mut sa, mut sl) = (0f64, 0f64);
        for p in rgba.chunks_exact(4) {
            let a = p[3] as f64 / 255.0;
            if a > 0.0 {
                let l = 0.2126 * srgb_to_lin(p[0] as f32) as f64
                    + 0.7152 * srgb_to_lin(p[1] as f32) as f64
                    + 0.0722 * srgb_to_lin(p[2] as f32) as f64;
                sa += a;
                sl += a * l;
            }
        }
        let mean_lin = if sa > 0.0 { (sl / sa) as f32 } else { 0.5 };
        Self { w, h, rgba, mean_lin, mips: [OnceLock::new(), OnceLock::new()] }
    }

    /// Straight RGBA8 pixels at full size.
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// High-quality (Lanczos3, alpha-premultiplied) resize to `w`x`h`, straight RGBA8 out.
    fn resized(&self, w: u32, h: u32) -> Vec<u8> {
        if w == self.w && h == self.h {
            return self.rgba.clone();
        }
        // Pick the smallest level that is still at least 2x the target.
        let (mut sw, mut sh, mut src): (u32, u32, &[u8]) = (self.w, self.h, &self.rgba);
        for lvl in &self.mips {
            if (sw / 2) < w * 2 || (sh / 2) < h * 2 {
                break;
            }
            let (pw, ph, prev) = (sw, sh, src);
            let m = lvl.get_or_init(|| {
                let (nw, nh) = ((pw / 2).max(1), (ph / 2).max(1));
                (nw, nh, lanczos(prev, pw, ph, nw, nh))
            });
            (sw, sh, src) = (m.0, m.1, &m.2);
        }
        lanczos(src, sw, sh, w, h)
    }
}

/// Lanczos3 resize of straight RGBA8 (alpha-premultiplied internally).
fn lanczos(src: &[u8], sw: u32, sh: u32, w: u32, h: u32) -> Vec<u8> {
    let src = fr::images::ImageRef::new(sw, sh, src, fr::PixelType::U8x4).expect("watermark buffer size");
    let mut dst = fr::images::Image::new(w, h, fr::PixelType::U8x4);
    let opts = fr::ResizeOptions::new().resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Lanczos3));
    fr::Resizer::new().resize(&src, &mut dst, &opts).expect("watermark resize");
    dst.into_vec()
}

struct Geometry {
    /// Scaled watermark size and top-left, displayed coordinates.
    w: u32,
    h: u32,
    px: i64,
    py: i64,
    /// Bounding box in stored coordinates.
    x0: i64,
    y0: i64,
    ow: usize,
    oh: usize,
}

impl InkSource {
    fn geometry(&self, sw: u32, sh: u32, orient: u8, s: &Settings) -> Geometry {
        let swap = orient >= 5;
        let (dw, dh) = if swap { (sh, sw) } else { (sw, sh) };
        let short = dw.min(dh) as f64;
        let w = ((short * s.size_pct as f64 / 100.0).round() as u32).max(1);
        let h = ((w as f64 * self.h as f64 / self.w as f64).round() as u32).max(1);
        let px = dw as i64 - (short * s.inset_x_pct as f64 / 100.0).round() as i64 - w as i64;
        let py = dh as i64 - (short * s.inset_y_pct as f64 / 100.0).round() as i64 - h as i64;
        let (ax, ay) = to_stored(orient, sw, sh, px, py);
        let (bx, by) = to_stored(orient, sw, sh, px + w as i64 - 1, py + h as i64 - 1);
        let (ow, oh) = if swap { (h as usize, w as usize) } else { (w as usize, h as usize) };
        Geometry { w, h, px, py, x0: ax.min(bx), y0: ay.min(by), ow, oh }
    }
}

/// A watermark ready to composite, in STORED pixel coordinates of one particular image.
pub struct Overlay {
    pub ink: Ink,
    /// Top-left in stored image coordinates (may be partly outside the image).
    pub x0: i64,
    pub y0: i64,
    pub w: usize,
    pub h: usize,
    /// Coverage 0..1.
    pub a: Vec<f32>,
    /// Premultiplied colour, sRGB levels 0..255 (colour * alpha).
    pub pm: Vec<[f32; 3]>,
    /// Weights for the light/dark decision: the strokes plus a little surrounding area.
    pub weight: Vec<f32>,
}

impl Overlay {
    pub fn x1(&self) -> i64 {
        self.x0 + self.w as i64
    }
    pub fn y1(&self) -> i64 {
        self.y0 + self.h as i64
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    ink: Ink,
    sw: u32,
    sh: u32,
    orient: u8,
    size: u32,
    ix: u32,
    iy: u32,
}

const CACHE_MAX: usize = 32;

pub struct Watermarks {
    white: InkSource,
    black: InkSource,
    cache: Mutex<HashMap<Key, Arc<Overlay>>>,
}

impl Watermarks {
    /// The neutral sample ("Your Signature") compiled into the program.
    pub fn bundled() -> Self {
        Self::new(
            InkSource::from_png_bytes(include_bytes!("../assets/sample-white.png")).expect("bundled White.png"),
            InkSource::from_png_bytes(include_bytes!("../assets/sample-black.png")).expect("bundled Black.png"),
        )
    }

    /// Bundled signatures, with either one optionally replaced by a PNG on disk.
    pub fn load(white: Option<&Path>, black: Option<&Path>) -> Result<Self> {
        let w = match white {
            Some(p) => InkSource::from_file(p)?,
            None => InkSource::from_png_bytes(include_bytes!("../assets/sample-white.png"))?,
        };
        let b = match black {
            Some(p) => InkSource::from_file(p)?,
            None => InkSource::from_png_bytes(include_bytes!("../assets/sample-black.png"))?,
        };
        Ok(Self::new(w, b))
    }

    pub fn from_images(white: image::RgbaImage, black: image::RgbaImage) -> Self {
        Self::new(InkSource::from_rgba(white), InkSource::from_rgba(black))
    }

    pub fn new(white: InkSource, black: InkSource) -> Self {
        Self { white, black, cache: Mutex::new(HashMap::new()) }
    }

    pub fn source(&self, ink: Ink) -> &InkSource {
        match ink {
            Ink::White => &self.white,
            Ink::Black => &self.black,
        }
    }

    /// Background brightness (linear) above which black ink wins.
    pub fn threshold_lin(&self, s: &Settings) -> f32 {
        match s.threshold {
            Some(t) => srgb_to_lin(t),
            None => {
                // WCAG-style contrast: (L1+0.05)/(L2+0.05). Equal for both inks at the
                // geometric mean.
                let lw = self.white.mean_lin.max(self.black.mean_lin) + 0.05;
                let lk = self.white.mean_lin.min(self.black.mean_lin) + 0.05;
                (lw * lk).sqrt() - 0.05
            }
        }
    }

    /// The threshold expressed as an sRGB grey level, for display.
    pub fn threshold_level(&self, s: &Settings) -> f32 {
        lin_to_srgb(self.threshold_lin(s))
    }

    /// Overlay for an image of stored size `sw`x`sh` with EXIF orientation `orient`.
    pub fn overlay(&self, ink: Ink, sw: u32, sh: u32, orient: u8, s: &Settings) -> Arc<Overlay> {
        let key = Key {
            ink,
            sw,
            sh,
            orient,
            size: s.size_pct.to_bits(),
            ix: s.inset_x_pct.to_bits(),
            iy: s.inset_y_pct.to_bits(),
        };
        if let Some(o) = self.cache.lock().unwrap().get(&key) {
            return o.clone();
        }
        let o = Arc::new(self.build(ink, sw, sh, orient, s));
        let mut c = self.cache.lock().unwrap();
        if c.len() >= CACHE_MAX {
            c.clear();
        }
        c.insert(key, o.clone());
        o
    }

    /// Stored-coordinate rectangle (x0, y0, x1, y1) the overlay would cover. Cheap.
    pub fn rect(&self, ink: Ink, sw: u32, sh: u32, orient: u8, s: &Settings) -> (i64, i64, i64, i64) {
        let g = self.source(ink).geometry(sw, sh, norm_orient(orient), s);
        (g.x0, g.y0, g.x0 + g.ow as i64, g.y0 + g.oh as i64)
    }

    fn build(&self, ink: Ink, sw: u32, sh: u32, orient: u8, s: &Settings) -> Overlay {
        let orient = norm_orient(orient);
        let src = self.source(ink);
        let Geometry { w, h, px, py, x0, y0, ow, oh } = src.geometry(sw, sh, orient, s);
        let scaled = src.resized(w, h);
        let n = ow * oh;
        let mut a = vec![0f32; n];
        let mut pm = vec![[0f32; 3]; n];
        for oy in 0..oh {
            for ox in 0..ow {
                let (xd, yd) = to_displayed(orient, sw, sh, x0 + ox as i64, y0 + oy as i64);
                let (lx, ly) = ((xd - px) as usize, (yd - py) as usize);
                let p = &scaled[(ly * w as usize + lx) * 4..][..4];
                let al = p[3] as f32 / 255.0;
                let i = oy * ow + ox;
                a[i] = al;
                pm[i] = [p[0] as f32 * al, p[1] as f32 * al, p[2] as f32 * al];
            }
        }
        // Only the white overlay is used for the light/dark decision.
        let weight = if ink == Ink::White { box_blur(&a, ow, oh, (ow.max(oh) / 100).max(2)) } else { Vec::new() };
        Overlay { ink, x0, y0, w: ow, h: oh, a, pm, weight }
    }

    /// Decide the ink from a luma sampler (sRGB level 0-255 at a stored pixel, or None if
    /// outside the image). Returns the ink and the measured background level.
    pub fn decide(
        &self,
        s: &Settings,
        ov: &Overlay,
        luma: impl Fn(i64, i64) -> Option<f32>,
    ) -> (Ink, f32) {
        let (mut sw, mut sl) = (0f64, 0f64);
        for oy in 0..ov.h {
            for ox in 0..ov.w {
                let wgt = ov.weight[oy * ov.w + ox];
                if wgt < 0.01 {
                    continue;
                }
                if let Some(y) = luma(ov.x0 + ox as i64, ov.y0 + oy as i64) {
                    sw += wgt as f64;
                    sl += (wgt * srgb_to_lin(y)) as f64;
                }
            }
        }
        let bg_lin = if sw > 0.0 { (sl / sw) as f32 } else { 0.0 };
        let ink = match s.color {
            ColorMode::White => Ink::White,
            ColorMode::Black => Ink::Black,
            ColorMode::Auto => {
                if bg_lin > self.threshold_lin(s) {
                    Ink::Black
                } else {
                    Ink::White
                }
            }
        };
        (ink, lin_to_srgb(bg_lin))
    }
}

fn norm_orient(o: u8) -> u8 {
    if (1..=8).contains(&o) { o } else { 1 }
}

/// Stored pixel -> displayed pixel for EXIF orientation `o` (stored size sw x sh).
fn to_displayed(o: u8, sw: u32, sh: u32, xs: i64, ys: i64) -> (i64, i64) {
    let (w, h) = (sw as i64, sh as i64);
    match o {
        2 => (w - 1 - xs, ys),
        3 => (w - 1 - xs, h - 1 - ys),
        4 => (xs, h - 1 - ys),
        5 => (ys, xs),
        6 => (h - 1 - ys, xs),
        7 => (h - 1 - ys, w - 1 - xs),
        8 => (ys, w - 1 - xs),
        _ => (xs, ys),
    }
}

/// Displayed pixel -> stored pixel (inverse of `to_displayed`).
fn to_stored(o: u8, sw: u32, sh: u32, xd: i64, yd: i64) -> (i64, i64) {
    let (w, h) = (sw as i64, sh as i64);
    match o {
        2 => (w - 1 - xd, yd),
        3 => (w - 1 - xd, h - 1 - yd),
        4 => (xd, h - 1 - yd),
        5 => (yd, xd),
        6 => (yd, h - 1 - xd),
        7 => (w - 1 - yd, h - 1 - xd),
        8 => (w - 1 - yd, xd),
        _ => (xd, yd),
    }
}

/// Separable box blur (radius r) normalised so a solid block stays 1.
fn box_blur(src: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let mut tmp = vec![0f32; w * h];
    let mut out = vec![0f32; w * h];
    let norm = 1.0 / (2 * r + 1) as f32;
    for y in 0..h {
        let row = &src[y * w..][..w];
        let mut acc = 0f32;
        for x in 0..=r.min(w - 1) {
            acc += row[x];
        }
        for x in 0..w {
            tmp[y * w + x] = acc * norm;
            if x + r + 1 < w {
                acc += row[x + r + 1];
            }
            if x >= r {
                acc -= row[x - r];
            }
        }
    }
    for x in 0..w {
        let mut acc = 0f32;
        for y in 0..=r.min(h - 1) {
            acc += tmp[y * w + x];
        }
        for y in 0..h {
            out[y * w + x] = (acc * norm).min(1.0);
            if y + r + 1 < h {
                acc += tmp[(y + r + 1) * w + x];
            }
            if y >= r {
                acc -= tmp[(y - r) * w + x];
            }
        }
    }
    out
}

/// Composite an overlay onto an interleaved 8-bit RGB(A) buffer in place (`ch` = 3 or 4).
/// The buffer is `bw`x`bh` in the same coordinate space as the overlay.
pub fn blend_rgb8(buf: &mut [u8], bw: usize, bh: usize, ch: usize, ov: &Overlay) {
    for oy in 0..ov.h {
        let y = ov.y0 + oy as i64;
        if y < 0 || y >= bh as i64 {
            continue;
        }
        for ox in 0..ov.w {
            let x = ov.x0 + ox as i64;
            if x < 0 || x >= bw as i64 {
                continue;
            }
            let i = oy * ov.w + ox;
            let a = ov.a[i];
            if a <= 0.0 {
                continue;
            }
            let p = &mut buf[(y as usize * bw + x as usize) * ch..][..3];
            for c in 0..3 {
                p[c] = (ov.pm[i][c] + p[c] as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}
