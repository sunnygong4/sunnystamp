//! Fallback for PNG / TIFF: full decode, blend, re-encode (lossless formats, so no quality
//! loss). ICC profiles are carried over for PNG.

use std::io::Cursor;

use anyhow::{Context, Result};
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader};

use crate::Settings;
use crate::wm::{Ink, Overlay, Watermarks};

pub struct Stamped {
    pub data: Vec<u8>,
    pub ink: Ink,
    pub bg: f32,
    pub width: u32,
    pub height: u32,
}

trait Px: Copy {
    fn to_f(self) -> f32; // 0..255
    fn from_f(v: f32) -> Self;
}
impl Px for u8 {
    fn to_f(self) -> f32 {
        self as f32
    }
    fn from_f(v: f32) -> Self {
        v.round().clamp(0.0, 255.0) as u8
    }
}
impl Px for u16 {
    fn to_f(self) -> f32 {
        self as f32 / 257.0
    }
    fn from_f(v: f32) -> Self {
        (v * 257.0).round().clamp(0.0, 65535.0) as u16
    }
}

fn process<T: Px>(buf: &mut [T], w: u32, h: u32, ch: usize, orient: u8, wms: &Watermarks, s: &Settings) -> (Ink, f32) {
    let (wu, hu) = (w as i64, h as i64);
    let ov_w = wms.overlay(Ink::White, w, h, orient, s);
    let (ink, bg) = {
        let b = &*buf;
        wms.decide(s, &ov_w, |x, y| {
            if x < 0 || y < 0 || x >= wu || y >= hu {
                return None;
            }
            let p = &b[(y as usize * w as usize + x as usize) * ch..];
            Some(0.299 * p[0].to_f() + 0.587 * p[1].to_f() + 0.114 * p[2].to_f())
        })
    };
    let ov = if ink == Ink::White { ov_w } else { wms.overlay(Ink::Black, w, h, orient, s) };
    blend(buf, w, h, ch, &ov);
    (ink, bg)
}

fn blend<T: Px>(buf: &mut [T], w: u32, h: u32, ch: usize, ov: &Overlay) {
    for oy in 0..ov.h {
        let y = ov.y0 + oy as i64;
        if y < 0 || y >= h as i64 {
            continue;
        }
        for ox in 0..ov.w {
            let x = ov.x0 + ox as i64;
            if x < 0 || x >= w as i64 {
                continue;
            }
            let i = oy * ov.w + ox;
            let a = ov.a[i];
            if a <= 0.0 {
                continue;
            }
            let p = &mut buf[(y as usize * w as usize + x as usize) * ch..][..ch];
            if ch == 4 {
                // Porter-Duff "over" onto a possibly transparent pixel.
                let da = p[3].to_f() / 255.0;
                let oa = a + da * (1.0 - a);
                for c in 0..3 {
                    let v = if oa > 0.0 { (ov.pm[i][c] + p[c].to_f() * da * (1.0 - a)) / oa } else { 0.0 };
                    p[c] = T::from_f(v);
                }
                p[3] = T::from_f(oa * 255.0);
            } else {
                for c in 0..3 {
                    p[c] = T::from_f(ov.pm[i][c] + p[c].to_f() * (1.0 - a));
                }
            }
        }
    }
}

pub fn stamp(bytes: &[u8], wms: &Watermarks, s: &Settings) -> Result<Stamped> {
    let fmt = image::guess_format(bytes).context("unrecognised image format")?;
    if !matches!(fmt, ImageFormat::Png | ImageFormat::Tiff) {
        anyhow::bail!("{fmt:?} files are not supported (JPEG, PNG and TIFF are)");
    }
    let mut dec = ImageReader::with_format(Cursor::new(bytes), fmt).into_decoder()?;
    let icc = dec.icc_profile().ok().flatten();
    let orient = dec.orientation().map(|o| o.to_exif()).unwrap_or(1);
    let img = DynamicImage::from_decoder(dec)?;
    let (w, h) = (img.width(), img.height());
    let sixteen = matches!(
        img,
        DynamicImage::ImageLuma16(_) | DynamicImage::ImageLumaA16(_) | DynamicImage::ImageRgb16(_) | DynamicImage::ImageRgba16(_)
    );
    let alpha = img.color().has_alpha();

    let (out_img, ink, bg) = match (sixteen, alpha) {
        (false, false) => {
            let mut b = img.into_rgb8();
            let r = process(&mut b, w, h, 3, orient, wms, s);
            (DynamicImage::ImageRgb8(b), r.0, r.1)
        }
        (false, true) => {
            let mut b = img.into_rgba8();
            let r = process(&mut b, w, h, 4, orient, wms, s);
            (DynamicImage::ImageRgba8(b), r.0, r.1)
        }
        (true, false) => {
            let mut b = img.into_rgb16();
            let r = process(&mut b, w, h, 3, orient, wms, s);
            (DynamicImage::ImageRgb16(b), r.0, r.1)
        }
        (true, true) => {
            let mut b = img.into_rgba16();
            let r = process(&mut b, w, h, 4, orient, wms, s);
            (DynamicImage::ImageRgba16(b), r.0, r.1)
        }
    };

    let mut data = Vec::new();
    match fmt {
        ImageFormat::Png => {
            let mut enc = image::codecs::png::PngEncoder::new_with_quality(
                &mut data,
                image::codecs::png::CompressionType::Fast,
                image::codecs::png::FilterType::Adaptive,
            );
            if let Some(icc) = icc {
                let _ = enc.set_icc_profile(icc);
            }
            out_img.write_with_encoder(enc)?;
        }
        _ => {
            let enc = image::codecs::tiff::TiffEncoder::new(Cursor::new(&mut data));
            out_img.write_with_encoder(enc)?;
        }
    }
    Ok(Stamped { data, ink, bg, width: w, height: h })
}
