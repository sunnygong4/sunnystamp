//! Watermark maker: turns a signature or logo into the transparent black + white PNG pair
//! SunnyStamp needs.
//!
//! Accepts:
//! - dark ink on white paper (a scan or a phone photo; uneven lighting is evened out),
//! - light ink on a dark background (inverted automatically),
//! - a PNG that is already transparent (its alpha is kept; the other colour is derived).

use anyhow::{Result, bail};
use image::{DynamicImage, Rgba, RgbaImage};

#[derive(Clone, Debug, PartialEq)]
pub struct MakerOptions {
    /// Flatten shadows / uneven paper lighting before separating ink from paper.
    pub even_lighting: bool,
    /// 0..1: how much faint grey (paper texture, shadows, smudges) is thrown away.
    pub cleanup: f32,
    /// 0..1: 0.5 keeps the ink's natural softness, higher makes strokes bolder.
    pub strength: f32,
    /// Ink colour of the source: None = detect, Some(true) = light ink on dark.
    pub light_ink: Option<bool>,
    /// Transparent margin added around the trimmed artwork, % of its larger side.
    pub margin_pct: f32,
}

impl Default for MakerOptions {
    fn default() -> Self {
        Self { even_lighting: true, cleanup: 0.3, strength: 0.5, light_ink: None, margin_pct: 4.0 }
    }
}

pub struct Made {
    pub black: RgbaImage,
    pub white: RgbaImage,
    /// The source already had transparency (alpha kept as-is).
    pub used_alpha: bool,
    /// The source was detected/treated as light ink on a dark background.
    pub light_ink: bool,
}

fn luma(p: &Rgba<u8>) -> f32 {
    (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32) / 255.0
}

/// Value at quantile `q` (0..1) of values in 0..1, via a 1024-bin histogram.
fn quantile(vals: impl Iterator<Item = f32>, q: f32) -> f32 {
    let mut h = [0u32; 1024];
    let mut n = 0u32;
    for v in vals {
        h[(v.clamp(0.0, 1.0) * 1023.0) as usize] += 1;
        n += 1;
    }
    let target = (q * n as f32) as u32;
    let mut acc = 0;
    for (i, &c) in h.iter().enumerate() {
        acc += c;
        if acc > target {
            return i as f32 / 1023.0;
        }
    }
    1.0
}

/// Paper brightness everywhere: bright quantile per block, smoothed, bilinearly upsampled.
fn background(l: &[f32], w: usize, h: usize) -> Vec<f32> {
    let bs = (w.max(h) / 24).max(8);
    let (gw, gh) = (w.div_ceil(bs), h.div_ceil(bs));
    let mut grid = vec![0f32; gw * gh];
    for gy in 0..gh {
        for gx in 0..gw {
            let it = (gy * bs..((gy + 1) * bs).min(h))
                .flat_map(|y| (gx * bs..((gx + 1) * bs).min(w)).map(move |x| (x, y)))
                .map(|(x, y)| l[y * w + x]);
            grid[gy * gw + gx] = quantile(it, 0.9);
        }
    }
    // Blocks that are mostly ink read too dark: take the max of each block's neighbourhood,
    // then smooth, so paper level is never under-estimated inside thick strokes.
    let mut g2 = grid.clone();
    for gy in 0..gh {
        for gx in 0..gw {
            let mut m = 0f32;
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let (x, y) = (gx as i32 + dx, gy as i32 + dy);
                    if x >= 0 && y >= 0 && (x as usize) < gw && (y as usize) < gh {
                        m = m.max(grid[y as usize * gw + x as usize]);
                    }
                }
            }
            g2[gy * gw + gx] = m;
        }
    }
    let mut out = vec![0f32; w * h];
    for y in 0..h {
        let fy = ((y as f32 + 0.5) / bs as f32 - 0.5).clamp(0.0, (gh - 1) as f32);
        let (y0, ty) = (fy.floor() as usize, fy.fract());
        let y1 = (y0 + 1).min(gh - 1);
        for x in 0..w {
            let fx = ((x as f32 + 0.5) / bs as f32 - 0.5).clamp(0.0, (gw - 1) as f32);
            let (x0, tx) = (fx.floor() as usize, fx.fract());
            let x1 = (x0 + 1).min(gw - 1);
            let a = g2[y0 * gw + x0] * (1.0 - tx) + g2[y0 * gw + x1] * tx;
            let b = g2[y1 * gw + x0] * (1.0 - tx) + g2[y1 * gw + x1] * tx;
            out[y * w + x] = (a * (1.0 - ty) + b * ty).max(0.05);
        }
    }
    out
}

/// Build the black + white pair from any source image.
pub fn make(src: &DynamicImage, o: &MakerOptions) -> Result<Made> {
    let rgba = src.to_rgba8();
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    if w < 4 || h < 4 {
        bail!("image is too small");
    }
    let px: Vec<&Rgba<u8>> = rgba.pixels().collect();
    let transparent = px.iter().filter(|p| p[3] < 250).count();
    let used_alpha = src.color().has_alpha() && transparent * 100 > w * h;

    // alpha (0..1) and ink "tone" (0 = black .. 1 = white) for the black version
    let mut alpha = vec![0f32; w * h];
    let mut tone = vec![0f32; w * h];
    let light_ink;
    if used_alpha {
        let (mut sa, mut sl) = (0f32, 0f32);
        for p in &px {
            let a = p[3] as f32 / 255.0;
            sa += a;
            sl += a * luma(p);
        }
        light_ink = o.light_ink.unwrap_or(sl / sa.max(1e-6) > 0.5);
        for (i, p) in px.iter().enumerate() {
            alpha[i] = p[3] as f32 / 255.0;
            let l = luma(p);
            // keep the ink's own shading (texture) in the black version
            tone[i] = if light_ink { 1.0 - l } else { l };
        }
        // a flat-coloured artwork reads as pure black, not grey
        let mean_tone = quantile(alpha.iter().zip(&tone).filter(|(a, _)| **a > 0.5).map(|(_, t)| *t), 0.5);
        if mean_tone > 0.0 {
            for t in tone.iter_mut() {
                *t = ((*t - mean_tone) * 0.5).max(0.0);
            }
        }
    } else {
        let mut l: Vec<f32> = px.iter().map(|p| luma(p)).collect();
        light_ink = o.light_ink.unwrap_or(quantile(l.iter().copied(), 0.5) < 0.5);
        if light_ink {
            for v in l.iter_mut() {
                *v = 1.0 - *v;
            }
        }
        let paper = if o.even_lighting {
            background(&l, w, h)
        } else {
            vec![quantile(l.iter().copied(), 0.85).max(0.05); w * h]
        };
        let dark: Vec<f32> = l.iter().zip(&paper).map(|(v, p)| (1.0 - v / p).clamp(0.0, 1.0)).collect();
        let ink = quantile(dark.iter().copied(), 0.998);
        if ink < 0.12 {
            bail!("no ink found: use dark ink on light paper (or light on dark) with good contrast");
        }
        let floor = 0.05 + o.cleanup.clamp(0.0, 1.0) * 0.45;
        let gamma = 1.5 - o.strength.clamp(0.0, 1.0) * 1.2;
        for i in 0..w * h {
            let x = ((dark[i] / ink - floor) / (1.0 - floor)).clamp(0.0, 1.0);
            alpha[i] = x.powf(gamma);
        }
    }

    // trim to the artwork plus a margin
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for y in 0..h {
        for x in 0..w {
            if alpha[y * w + x] > 0.04 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    if x0 > x1 {
        bail!("nothing left after cleanup: lower the cleanup slider");
    }
    let m = ((x1 - x0).max(y1 - y0) as f32 * o.margin_pct.max(0.0) / 100.0).round() as i64;
    let (cx0, cy0) = (x0 as i64 - m, y0 as i64 - m);
    let (cw, ch) = ((x1 - x0 + 1) as i64 + 2 * m, (y1 - y0 + 1) as i64 + 2 * m);
    let mut black = RgbaImage::new(cw as u32, ch as u32);
    let mut white = RgbaImage::new(cw as u32, ch as u32);
    for oy in 0..ch {
        for ox in 0..cw {
            let (sx, sy) = (cx0 + ox, cy0 + oy);
            if sx < 0 || sy < 0 || sx >= w as i64 || sy >= h as i64 {
                continue;
            }
            let i = sy as usize * w + sx as usize;
            let a = (alpha[i] * 255.0).round() as u8;
            if a == 0 {
                continue;
            }
            let t = (tone[i] * 255.0).round() as u8;
            black.put_pixel(ox as u32, oy as u32, Rgba([t, t, t, a]));
            white.put_pixel(ox as u32, oy as u32, Rgba([255 - t, 255 - t, 255 - t, a]));
        }
    }
    Ok(Made { black, white, used_alpha, light_ink })
}

/// Downscaled copy for live preview (long side <= `max`).
pub fn preview_source(src: &DynamicImage, max: u32) -> DynamicImage {
    if src.width().max(src.height()) <= max {
        src.clone()
    } else {
        src.resize(max, max, image::imageops::FilterType::Triangle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paper_with_stroke(shadow: bool) -> DynamicImage {
        let (w, h) = (400u32, 200u32);
        let mut img = image::RgbImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                // paper 235, darker towards the left if `shadow`
                let mut v = 235.0 - if shadow { (w - x) as f32 * 0.25 } else { 0.0 };
                if (90..110).contains(&y) && (100..300).contains(&x) {
                    v = 30.0; // the "ink"
                }
                img.put_pixel(x, y, image::Rgb([v as u8; 3]));
            }
        }
        DynamicImage::ImageRgb8(img)
    }

    #[test]
    fn separates_ink_from_paper_and_trims() {
        for shadow in [false, true] {
            let m = make(&paper_with_stroke(shadow), &MakerOptions::default()).unwrap();
            assert!(!m.used_alpha && !m.light_ink);
            // trimmed to the 200x20 stroke + 4% margin (8 px)
            assert_eq!((m.black.width(), m.black.height()), (216, 36));
            let mid = m.black.get_pixel(108, 18);
            assert!(mid[3] > 240 && mid[0] < 10, "ink should be opaque black: {mid:?}");
            let wmid = m.white.get_pixel(108, 18);
            assert!(wmid[0] > 245 && wmid[3] == mid[3]);
            assert_eq!(m.black.get_pixel(1, 1)[3], 0, "paper should be transparent");
        }
    }

    #[test]
    fn light_ink_on_dark_is_detected() {
        let mut img = paper_with_stroke(false).to_rgb8();
        image::imageops::invert(&mut img);
        let m = make(&DynamicImage::ImageRgb8(img), &MakerOptions::default()).unwrap();
        assert!(m.light_ink);
        assert!(m.black.get_pixel(108, 18)[3] > 240);
    }

    #[test]
    fn transparent_input_keeps_alpha_and_derives_other_colour() {
        let mut img = RgbaImage::new(100, 50);
        for y in 20..30 {
            for x in 10..90 {
                img.put_pixel(x, y, Rgba([255, 255, 255, 200]));
            }
        }
        let m = make(&DynamicImage::ImageRgba8(img), &MakerOptions::default()).unwrap();
        assert!(m.used_alpha && m.light_ink);
        let p = m.black.get_pixel(40, 6);
        assert_eq!(p[3], 200);
        assert!(p[0] < 10);
        assert!(m.white.get_pixel(40, 6)[0] > 245);
    }

    #[test]
    fn blank_page_is_rejected() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(100, 100, image::Rgb([240, 240, 240])));
        assert!(make(&img, &MakerOptions::default()).is_err());
    }
}
