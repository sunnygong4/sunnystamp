//! Small stamped preview for the GUI (decodes JPEGs at 1/2-1/8 scale, so it is quick).

use std::path::Path;

use anyhow::{Context, Result};
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage};

use crate::Settings;
use crate::wm::{Ink, Watermarks, blend_rgb8};

pub struct Preview {
    pub rgba: Vec<u8>,
    pub w: u32,
    pub h: u32,
    pub ink: Ink,
    pub bg: f32,
}

pub fn render(path: &Path, wms: &Watermarks, s: &Settings, max_side: u32) -> Result<Preview> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut img = if bytes.starts_with(&[0xFF, 0xD8]) {
        let (buf, w, h, o) = crate::jpeg::decode_scaled(&bytes, max_side)?;
        let mut d = DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, buf).context("preview buffer")?);
        d.apply_orientation(Orientation::from_exif(o).unwrap_or(Orientation::NoTransforms));
        d
    } else {
        let mut dec = ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format()?.into_decoder()?;
        let o = dec.orientation().unwrap_or(Orientation::NoTransforms);
        let mut d = DynamicImage::from_decoder(dec)?;
        d.apply_orientation(o);
        d
    };
    if img.width().max(img.height()) > max_side {
        img = img.resize(max_side, max_side, image::imageops::FilterType::Triangle);
    }
    let mut rgb = img.into_rgb8();
    let (w, h) = rgb.dimensions();
    let ov_w = wms.overlay(Ink::White, w, h, 1, s);
    let (ink, bg) = {
        let b: &RgbImage = &rgb;
        wms.decide(s, &ov_w, |x, y| {
            if x < 0 || y < 0 || x >= w as i64 || y >= h as i64 {
                return None;
            }
            let p = b.get_pixel(x as u32, y as u32).0;
            Some(0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32)
        })
    };
    let ov = if ink == Ink::White { ov_w } else { wms.overlay(Ink::Black, w, h, 1, s) };
    blend_rgb8(&mut rgb, w as usize, h as usize, 3, &ov);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for p in rgb.pixels() {
        rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
    }
    Ok(Preview { rgba, w, h, ink, bg })
}
