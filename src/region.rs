//! The DCT-domain edit shared by both JPEG paths: reconstruct the blocks under the signature,
//! decide the ink, blend, and re-quantise only the blocks the signature actually touches.

use anyhow::{Result, bail};

use crate::wm::{Ink, Watermarks};
use crate::{Settings, dct};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Ycc,
    Rgb,
    Gray,
}

/// One colour component as the entropy coder sees it.
#[derive(Clone, Debug)]
pub struct Comp {
    pub h: usize,
    pub v: usize,
    /// Quantisation table, natural order.
    pub q: [u16; 64],
    /// Real (non-padding) blocks.
    pub wib: usize,
    pub hib: usize,
}

/// Pixel rectangle that will be rewritten, aligned to MCU boundaries.
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub rx0: i64,
    pub ry0: i64,
    pub rx1: i64,
    pub ry1: i64,
}

#[derive(Clone, Copy)]
pub struct EditedBlock {
    pub bx: usize,
    pub by: usize,
    /// Quantised coefficients, natural order.
    pub q: [i16; 64],
    /// The same before rounding (coefficient / quant step), for constrained re-coding.
    pub ideal: [f32; 64],
}

pub struct Edit {
    pub ink: Ink,
    pub bg: f32,
    /// Per component, the re-quantised blocks.
    pub blocks: Vec<Vec<EditedBlock>>,
}

impl Edit {
    pub fn changed(&self) -> usize {
        self.blocks.iter().map(|b| b.len()).sum()
    }
}

/// The MCU-aligned area covering either ink's overlay, or None if it misses the image.
pub fn region(
    wms: &Watermarks,
    s: &Settings,
    iw: u32,
    ih: u32,
    orient: u8,
    maxh: usize,
    maxv: usize,
) -> Option<Region> {
    let a = wms.rect(Ink::White, iw, ih, orient, s);
    let b = wms.rect(Ink::Black, iw, ih, orient, s);
    let x0 = a.0.min(b.0).max(0);
    let y0 = a.1.min(b.1).max(0);
    let x1 = a.2.max(b.2).min(iw as i64);
    let y1 = a.3.max(b.3).min(ih as i64);
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    let (mw, mh) = (8 * maxh as i64, 8 * maxv as i64);
    Some(Region {
        rx0: x0 / mw * mw,
        ry0: y0 / mh * mh,
        rx1: (x1 + mw - 1) / mw * mw,
        ry1: (y1 + mh - 1) / mh * mh,
    })
}

#[inline]
fn ycc_to_rgb(p: [f32; 3]) -> [f32; 3] {
    let (y, cb, cr) = (p[0], p[1] - 128.0, p[2] - 128.0);
    [y + 1.402 * cr, y - 0.344136 * cb - 0.714136 * cr, y + 1.772 * cb]
}

#[inline]
fn rgb_to_ycc(r: f32, g: f32, b: f32) -> [f32; 3] {
    [
        0.299 * r + 0.587 * g + 0.114 * b,
        -0.168736 * r - 0.331264 * g + 0.5 * b + 128.0,
        0.5 * r - 0.418688 * g - 0.081312 * b + 128.0,
    ]
}

struct Plane {
    fx: usize,
    fy: usize,
    bx0: usize,
    by0: usize,
    nbx: usize,
    nby: usize,
    pw: usize,
    ph: usize,
    q: [f32; 64],
    data: Vec<f32>,
}

/// Run the edit. `get(c, bx, by)` returns component `c`'s block at block coords (natural order).
#[allow(clippy::too_many_arguments)]
pub fn apply(
    comps: &[Comp],
    kind: Kind,
    iw: u32,
    ih: u32,
    orient: u8,
    reg: &Region,
    wms: &Watermarks,
    s: &Settings,
    mut get: impl FnMut(usize, usize, usize) -> [i16; 64],
) -> Result<Edit> {
    let maxh = comps.iter().map(|c| c.h).max().unwrap_or(1);
    let maxv = comps.iter().map(|c| c.v).max().unwrap_or(1);
    let (rw, rh) = ((reg.rx1 - reg.rx0) as usize, (reg.ry1 - reg.ry0) as usize);
    let (rx0, ry0) = (reg.rx0, reg.ry0);

    // ---- reconstruct each component plane over the region
    let mut planes = Vec::with_capacity(comps.len());
    for (c, cp) in comps.iter().enumerate() {
        if maxh % cp.h != 0 || maxv % cp.v != 0 {
            bail!("unusual chroma subsampling is not supported");
        }
        let (fx, fy) = (maxh / cp.h, maxv / cp.v);
        let (nbx, nby) = (rw / (8 * fx), rh / (8 * fy));
        let mut pl = Plane {
            fx,
            fy,
            bx0: rx0 as usize / (8 * fx),
            by0: ry0 as usize / (8 * fy),
            nbx,
            nby,
            pw: nbx * 8,
            ph: nby * 8,
            q: [0.0; 64],
            data: vec![128.0; nbx * 8 * nby * 8],
        };
        for k in 0..64 {
            pl.q[k] = cp.q[k].max(1) as f32;
        }
        let (mut f, mut out) = ([0f32; 64], [0f32; 64]);
        for bj in 0..nby {
            for bi in 0..nbx {
                let (bx, by) = (pl.bx0 + bi, pl.by0 + bj);
                if bx >= cp.wib || by >= cp.hib {
                    continue;
                }
                let b = get(c, bx, by);
                for k in 0..64 {
                    f[k] = b[k] as f32 * pl.q[k];
                }
                dct::idct(&f, &mut out);
                for y in 0..8 {
                    let row = &mut pl.data[(bj * 8 + y) * pl.pw + bi * 8..][..8];
                    for x in 0..8 {
                        row[x] = out[y * 8 + x] + 128.0;
                    }
                }
            }
        }
        planes.push(pl);
    }

    // ---- full-resolution pixels (nearest upsampling of chroma; exact inverse of the box
    // downsampling below for untouched samples)
    let mut pix = vec![[0f32; 3]; rw * rh];
    for py in 0..rh {
        for px in 0..rw {
            let p = &mut pix[py * rw + px];
            for (c, pl) in planes.iter().enumerate() {
                p[c] = pl.data[(py / pl.fy) * pl.pw + px / pl.fx];
            }
        }
    }

    // ---- decide
    let in_img = |x: i64, y: i64| x >= 0 && y >= 0 && x < iw as i64 && y < ih as i64;
    let ov_w = wms.overlay(Ink::White, iw, ih, orient, s);
    let (ink, bg) = wms.decide(s, &ov_w, |x, y| {
        if !in_img(x, y) || x < rx0 || y < ry0 || x >= reg.rx1 || y >= reg.ry1 {
            return None;
        }
        let p = pix[(y - ry0) as usize * rw + (x - rx0) as usize];
        Some(match kind {
            Kind::Rgb => 0.299 * p[0] + 0.587 * p[1] + 0.114 * p[2],
            _ => p[0],
        })
    });
    let ov = if ink == Ink::White { ov_w } else { wms.overlay(Ink::Black, iw, ih, orient, s) };

    // ---- blend
    let mut touched = vec![false; rw * rh];
    for oy in 0..ov.h {
        for ox in 0..ov.w {
            let i = oy * ov.w + ox;
            let a = ov.a[i];
            if a <= 0.0 {
                continue;
            }
            let (x, y) = (ov.x0 + ox as i64, ov.y0 + oy as i64);
            if !in_img(x, y) || x < rx0 || y < ry0 || x >= reg.rx1 || y >= reg.ry1 {
                continue;
            }
            let pi = (y - ry0) as usize * rw + (x - rx0) as usize;
            let pm = ov.pm[i];
            let k = 1.0 - a;
            let p = &mut pix[pi];
            match kind {
                Kind::Ycc => {
                    let rgb = ycc_to_rgb(*p);
                    *p = rgb_to_ycc(
                        pm[0] + rgb[0].clamp(0.0, 255.0) * k,
                        pm[1] + rgb[1].clamp(0.0, 255.0) * k,
                        pm[2] + rgb[2].clamp(0.0, 255.0) * k,
                    );
                }
                Kind::Rgb => {
                    for c in 0..3 {
                        p[c] = pm[c] + p[c].clamp(0.0, 255.0) * k;
                    }
                }
                Kind::Gray => {
                    let pmy = 0.299 * pm[0] + 0.587 * pm[1] + 0.114 * pm[2];
                    p[0] = pmy + p[0].clamp(0.0, 255.0) * k;
                }
            }
            touched[pi] = true;
        }
    }

    // ---- back to each component's resolution; re-quantise only touched blocks
    let mut out_blocks = Vec::with_capacity(comps.len());
    for (c, (pl, cp)) in planes.iter_mut().zip(comps).enumerate() {
        let mut st = vec![false; pl.pw * pl.ph];
        for sy in 0..pl.ph {
            for sx in 0..pl.pw {
                let (px0, py0) = (sx * pl.fx, sy * pl.fy);
                let mut any = false;
                'f: for py in py0..py0 + pl.fy {
                    for px in px0..px0 + pl.fx {
                        if touched[py * rw + px] {
                            any = true;
                            break 'f;
                        }
                    }
                }
                if !any {
                    continue;
                }
                let (mut sum, mut n) = (0f32, 0u32);
                for py in py0..py0 + pl.fy {
                    for px in px0..px0 + pl.fx {
                        if in_img(rx0 + px as i64, ry0 + py as i64) {
                            sum += pix[py * rw + px][c];
                            n += 1;
                        }
                    }
                }
                if n > 0 {
                    pl.data[sy * pl.pw + sx] = sum / n as f32;
                    st[sy * pl.pw + sx] = true;
                }
            }
        }

        let mut list = Vec::new();
        let (mut p, mut f) = ([0f32; 64], [0f32; 64]);
        for bj in 0..pl.nby {
            for bi in 0..pl.nbx {
                let (bx, by) = (pl.bx0 + bi, pl.by0 + bj);
                if bx >= cp.wib || by >= cp.hib {
                    continue;
                }
                let any = (0..8).any(|y| {
                    let base = (bj * 8 + y) * pl.pw + bi * 8;
                    st[base..base + 8].iter().any(|&t| t)
                });
                if !any {
                    continue;
                }
                for y in 0..8 {
                    for x in 0..8 {
                        p[y * 8 + x] = pl.data[(bj * 8 + y) * pl.pw + bi * 8 + x] - 128.0;
                    }
                }
                dct::fdct(&p, &mut f);
                let mut b = [0i16; 64];
                let mut ideal = [0f32; 64];
                for k in 0..64 {
                    let lim = if k == 0 { 2047.0 } else { 1023.0 };
                    ideal[k] = (f[k] / pl.q[k]).clamp(-lim, lim);
                    b[k] = ideal[k].round() as i16;
                }
                list.push(EditedBlock { bx, by, q: b, ideal });
            }
        }
        out_blocks.push(list);
    }
    Ok(Edit { ink, bg, blocks: out_blocks })
}
