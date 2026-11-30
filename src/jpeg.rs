//! Lossless-outside-the-corner JPEG stamping.
//!
//! The whole file is entropy-decoded to DCT coefficients (no IDCT, no colour conversion),
//! only the blocks under the signature are reconstructed, blended and re-quantised with the
//! file's own tables, and the coefficients are entropy-coded back out. Every block the
//! signature does not touch is bit-identical to the original; all APPn/COM markers
//! (EXIF, XMP, ICC, IPTC...) are copied verbatim.

use std::ffi::{c_int, c_uint, c_ulong};
use std::mem;
use std::panic::{self, AssertUnwindSafe};

use anyhow::{Result, anyhow, bail};
use mozjpeg_sys::*;

use crate::region::{self, Comp, Kind};
use crate::wm::{Ink, Watermarks};
use crate::{Settings, VERSION, exif};

// ---------------------------------------------------------------- libjpeg plumbing

struct JpegError(String);

unsafe extern "C-unwind" fn error_exit(cinfo: &mut jpeg_common_struct) {
    let mut msg = String::from("libjpeg error");
    // SAFETY: libjpeg always passes a struct whose `err` we installed.
    unsafe {
        let err = &*cinfo.err;
        if let Some(fmt) = err.format_message {
            let buf = [0u8; 80];
            fmt(cinfo, &buf);
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            msg = String::from_utf8_lossy(&buf[..end]).into_owned();
        }
    }
    // resume_unwind skips the panic hook, so nothing is printed.
    panic::resume_unwind(Box::new(JpegError(msg)));
}

unsafe extern "C-unwind" fn silence(_: &mut jpeg_common_struct, _: c_int) {}

fn new_err() -> Box<jpeg_error_mgr> {
    // SAFETY: plain C struct, all-zero is a valid "unset" state before jpeg_std_error.
    let mut e: Box<jpeg_error_mgr> = Box::new(unsafe { mem::zeroed() });
    unsafe { jpeg_std_error(&mut e) };
    e.error_exit = Some(error_exit);
    e.emit_message = Some(silence);
    e
}

pub(crate) struct Decomp {
    pub c: Box<jpeg_decompress_struct>,
    _err: Box<jpeg_error_mgr>,
}

impl Decomp {
    pub fn new(data: &[u8]) -> Self {
        let mut err = new_err();
        // SAFETY: zeroed is the documented pre-create state; err outlives c (same struct).
        let mut c: Box<jpeg_decompress_struct> = Box::new(unsafe { mem::zeroed() });
        c.common.err = &mut *err;
        unsafe {
            jpeg_create_decompress(&mut *c);
            jpeg_mem_src(&mut c, data.as_ptr(), data.len() as c_ulong);
        }
        Decomp { c, _err: err }
    }

    /// Saved markers as (code, pointer, len). Valid until `self` is dropped.
    fn markers(&self) -> Vec<(u8, *const u8, usize)> {
        let mut v = Vec::new();
        let mut m = self.c.marker_list;
        while !m.is_null() {
            // SAFETY: libjpeg-owned linked list, alive as long as the decompressor.
            unsafe {
                v.push(((*m).marker, (*m).data as *const u8, (*m).data_length as usize));
                m = (*m).next;
            }
        }
        v
    }
}

impl Drop for Decomp {
    fn drop(&mut self) {
        unsafe { jpeg_destroy_decompress(&mut self.c) }
    }
}

struct Compress {
    c: Box<jpeg_compress_struct>,
    _err: Box<jpeg_error_mgr>,
    out: Box<(*mut u8, c_ulong)>,
}

impl Compress {
    fn new() -> Self {
        let mut err = new_err();
        let mut c: Box<jpeg_compress_struct> = Box::new(unsafe { mem::zeroed() });
        c.common.err = &mut *err;
        unsafe { jpeg_create_compress(&mut *c) };
        Compress { c, _err: err, out: Box::new((std::ptr::null_mut(), 0)) }
    }
}

impl Drop for Compress {
    fn drop(&mut self) {
        unsafe {
            jpeg_destroy_compress(&mut self.c);
            if !self.out.0.is_null() {
                libc::free(self.out.0 as *mut libc::c_void);
            }
        }
    }
}

fn catch<T>(f: impl FnOnce() -> Result<T>) -> Result<T> {
    match panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(e) => match e.downcast::<JpegError>() {
            Ok(j) => Err(anyhow!("JPEG: {}", j.0)),
            Err(e) => panic::resume_unwind(e),
        },
    }
}

fn slice<'a>(p: *const u8, n: usize) -> &'a [u8] {
    if p.is_null() || n == 0 { &[] } else { unsafe { std::slice::from_raw_parts(p, n) } }
}

// ---------------------------------------------------------------- frame header scan

#[derive(Debug, Clone)]
pub struct Sof {
    pub precision: u8,
    pub progressive: bool,
    pub width: u32,
    pub height: u32,
    /// (h, v) sampling factors per component.
    pub comps: Vec<(u8, u8)>,
}

/// Find the SOFn segment without touching the entropy-coded data.
pub fn scan_sof(d: &[u8]) -> Option<Sof> {
    if d.len() < 4 || d[0] != 0xFF || d[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 4 <= d.len() {
        if d[i] != 0xFF {
            return None;
        }
        let m = d[i + 1];
        if m == 0xFF {
            i += 1;
            continue;
        }
        if m == 0x01 || (0xD0..=0xD8).contains(&m) {
            i += 2;
            continue;
        }
        let len = u16::from_be_bytes([d[i + 2], d[i + 3]]) as usize;
        if (0xC0..=0xCF).contains(&m) && m != 0xC4 && m != 0xC8 && m != 0xCC {
            let s = d.get(i + 4..i + 2 + len)?;
            let n = *s.get(5)? as usize;
            let mut comps = Vec::with_capacity(n);
            for k in 0..n {
                let b = *s.get(6 + k * 3 + 1)?;
                comps.push((b >> 4, b & 15));
            }
            return Some(Sof {
                precision: s[0],
                progressive: matches!(m, 0xC2 | 0xC6 | 0xCA | 0xCE),
                height: u16::from_be_bytes([s[1], s[2]]) as u32,
                width: u16::from_be_bytes([s[3], s[4]]) as u32,
                comps,
            });
        }
        if m == 0xDA || m == 0xD9 {
            return None;
        }
        i += 2 + len;
    }
    None
}

/// Rough peak memory to stamp this JPEG (coefficient arrays + output buffer).
pub fn estimate_mem(data: &[u8]) -> Option<u64> {
    let s = scan_sof(data)?;
    let mh = s.comps.iter().map(|c| c.0).max()?.max(1) as f64;
    let mv = s.comps.iter().map(|c| c.1).max()?.max(1) as f64;
    let frac: f64 = s.comps.iter().map(|&(h, v)| h as f64 * v as f64 / (mh * mv)).sum();
    // Baseline files take the splice path, which only holds the bottom strip's coefficients.
    let rows = if s.progressive { 1.0 } else { (0.2 * s.width.min(s.height) as f64 / s.height.max(1) as f64).min(1.0) };
    Some((s.width as f64 * s.height as f64 * frac * 2.0 * rows) as u64 + data.len() as u64 * 3)
}

// ---------------------------------------------------------------- stamping

pub struct Stamped {
    pub data: Vec<u8>,
    pub ink: Ink,
    /// Measured background level (sRGB 0-255) under the signature.
    pub bg: f32,
    pub width: u32,
    pub height: u32,
    /// DCT blocks re-encoded / total blocks in the image.
    pub blocks_changed: usize,
    pub blocks_total: usize,
}

pub enum Outcome {
    Stamped(Stamped),
    AlreadyStamped,
}

/// Read or write `nby` block rows starting at `by0`, `v` rows per access (libjpeg's limit).
unsafe fn for_block_rows(
    d: &mut Decomp,
    arr: *mut jvirt_barray_control,
    by0: usize,
    nby: usize,
    v: usize,
    writable: bool,
    mut f: impl FnMut(usize, JBLOCKROW),
) {
    let access = unsafe { (*d.c.common.mem).access_virt_barray.expect("access_virt_barray") };
    let mut r = by0;
    let end = by0 + nby;
    while r < end {
        let n = v.min(end - r);
        let rows = unsafe { access(&mut d.c.common, arr, r as JDIMENSION, n as JDIMENSION, writable as boolean) };
        for i in 0..n {
            f(r + i - by0, unsafe { *rows.add(i) });
        }
        r += n;
    }
}

/// Stamp a JPEG held in memory. `force` re-stamps files that already carry the SunnyStamp tag.
pub fn stamp(input: &[u8], wms: &Watermarks, s: &Settings, force: bool) -> Result<Outcome> {
    let sof = scan_sof(input).ok_or_else(|| anyhow!("not a readable JPEG (no frame header)"))?;
    if sof.precision != 8 {
        bail!("{}-bit JPEG is not supported", sof.precision);
    }
    if let Some(o) = crate::splice::try_stamp(input, wms, s, force) {
        return Ok(o);
    }
    catch(|| stamp_inner(input, wms, s, force))
}

fn stamp_inner(input: &[u8], wms: &Watermarks, s: &Settings, force: bool) -> Result<Outcome> {
    let mut d = Decomp::new(input);
    unsafe {
        for m in 0xE0..=0xEF {
            jpeg_save_markers(&mut d.c, m, 0xFFFF);
        }
        jpeg_save_markers(&mut d.c, 0xFE, 0xFFFF);
        jpeg_read_header(&mut d.c, 1);
    }

    let markers = d.markers();
    let mut orient = 1u8;
    let mut already = false;
    for &(m, p, n) in &markers {
        let data = slice(p, n);
        if m == 0xFE && crate::is_stamp_comment(data) {
            already = true;
        }
        if m == 0xE1 {
            if let Some(o) = exif::orientation_from_app1(data) {
                orient = o;
            }
        }
    }
    if already && !force {
        return Ok(Outcome::AlreadyStamped);
    }

    let nc = d.c.num_components as usize;
    let kind = match (d.c.jpeg_color_space, nc) {
        (J_COLOR_SPACE::JCS_YCbCr, 3) => Kind::Ycc,
        (J_COLOR_SPACE::JCS_RGB, 3) => Kind::Rgb,
        (J_COLOR_SPACE::JCS_GRAYSCALE, 1) => Kind::Gray,
        _ => bail!("unsupported JPEG colour space ({} components, e.g. CMYK)", nc),
    };

    let coefs = unsafe { jpeg_read_coefficients(&mut d.c) };
    if coefs.is_null() {
        bail!("could not read JPEG coefficients");
    }

    let (iw, ih) = (d.c.image_width, d.c.image_height);
    let mut comps = Vec::with_capacity(nc);
    let mut blocks_total = 0usize;
    for c in 0..nc {
        let ci = unsafe { &*d.c.comp_info.add(c) };
        if ci.quant_table.is_null() {
            bail!("missing quantisation table");
        }
        comps.push(Comp {
            h: ci.h_samp_factor.max(1) as usize,
            v: ci.v_samp_factor.max(1) as usize,
            q: unsafe { (*ci.quant_table).quantval },
            wib: ci.width_in_blocks as usize,
            hib: ci.height_in_blocks as usize,
        });
        blocks_total += ci.width_in_blocks as usize * ci.height_in_blocks as usize;
    }
    let maxh = d.c.max_h_samp_factor.max(1) as usize;
    let maxv = d.c.max_v_samp_factor.max(1) as usize;
    let reg = region::region(wms, s, iw, ih, orient, maxh, maxv)
        .ok_or_else(|| anyhow!("watermark falls outside the image"))?;

    // Copy the region's blocks out of libjpeg's arrays (v_samp rows per access).
    let mut grids: Vec<(usize, usize, usize, usize, Vec<JBLOCK>)> = Vec::with_capacity(nc);
    for (c, cp) in comps.iter().enumerate() {
        let (fx, fy) = (maxh / cp.h, maxv / cp.v);
        let (bx0, by0) = (reg.rx0 as usize / (8 * fx), reg.ry0 as usize / (8 * fy));
        let nbx = (reg.rx1 - reg.rx0) as usize / (8 * fx);
        let nby = (reg.ry1 - reg.ry0) as usize / (8 * fy);
        let mut g = vec![[0i16; 64]; nbx * nby];
        unsafe {
            for_block_rows(&mut d, *coefs.add(c), by0, nby, cp.v, false, |j, row| {
                for i in 0..nbx {
                    g[j * nbx + i] = *row.add(bx0 + i);
                }
            });
        }
        grids.push((bx0, by0, nbx, nby, g));
    }
    let edit = region::apply(&comps, kind, iw, ih, orient, &reg, wms, s, |c, bx, by| {
        let (bx0, by0, nbx, _, g) = &grids[c];
        g[(by - by0) * nbx + (bx - bx0)]
    })?;
    let (ink, bg) = (edit.ink, edit.bg);
    let blocks_changed = edit.changed();
    for (c, list) in edit.blocks.iter().enumerate() {
        let (bx0, by0, nbx, nby, _) = grids[c];
        let mut grid: Vec<Option<JBLOCK>> = vec![None; nbx * nby];
        for e in list {
            grid[(e.by - by0) * nbx + (e.bx - bx0)] = Some(e.q);
        }
        unsafe {
            for_block_rows(&mut d, *coefs.add(c), by0, nby, comps[c].v, true, |j, row| {
                for i in 0..nbx {
                    if let Some(b) = grid[j * nbx + i] {
                        *row.add(bx0 + i) = b;
                    }
                }
            });
        }
    }

    // ---- write it back out
    let mut cm = Compress::new();
    unsafe {
        jpeg_c_set_int_param(&mut cm.c, JINT_COMPRESS_PROFILE, JCP_FASTEST as c_int);
        jpeg_copy_critical_parameters(&d.c, &mut cm.c);
        // Always baseline + optimised Huffman (what Lightroom writes). Re-emitting progressive
        // scans crashes inside mozjpeg's progressive encoder in this transcoding mode.
        cm.c.optimize_coding = 1;
        let out = &mut *cm.out;
        jpeg_mem_dest(&mut cm.c, &mut out.0, &mut out.1);
        jpeg_write_coefficients(&mut cm.c, coefs);
        for &(m, p, n) in &markers {
            let data = slice(p, n);
            if cm.c.write_JFIF_header != 0 && m == 0xE0 && data.starts_with(b"JFIF\0") {
                continue;
            }
            if cm.c.write_Adobe_marker != 0 && m == 0xEE && data.starts_with(b"Adobe") {
                continue;
            }
            if m == 0xFE && crate::is_stamp_comment(data) {
                continue;
            }
            jpeg_write_marker(&mut cm.c, m as c_int, data.as_ptr(), data.len() as c_uint);
        }
        let tag = format!("SunnyStamp {VERSION} ({} ink)", ink.name());
        jpeg_write_marker(&mut cm.c, 0xFE, tag.as_ptr(), tag.len() as c_uint);
        jpeg_finish_compress(&mut cm.c);
        jpeg_finish_decompress(&mut d.c);
    }
    let data = slice(cm.out.0, cm.out.1 as usize).to_vec();
    Ok(Outcome::Stamped(Stamped { data, ink, bg, width: iw, height: ih, blocks_changed, blocks_total }))
}

// ---------------------------------------------------------------- fast preview decode

/// Decode a downscaled RGB8 copy using libjpeg's DCT scaling (1/2, 1/4, 1/8).
/// Returns (rgb, width, height, exif orientation). The long side is >= `min_long` when the
/// file is big enough.
pub fn decode_scaled(data: &[u8], min_long: u32) -> Result<(Vec<u8>, u32, u32, u8)> {
    catch(|| {
        let mut d = Decomp::new(data);
        unsafe {
            jpeg_save_markers(&mut d.c, 0xE1, 0xFFFF);
            jpeg_read_header(&mut d.c, 1);
        }
        let mut orient = 1;
        for (m, p, n) in d.markers() {
            if m == 0xE1 {
                if let Some(o) = exif::orientation_from_app1(slice(p, n)) {
                    orient = o;
                }
            }
        }
        let long = d.c.image_width.max(d.c.image_height);
        let mut denom = 1;
        for cand in [2u32, 4, 8] {
            if long / cand >= min_long {
                denom = cand;
            }
        }
        d.c.scale_num = 1;
        d.c.scale_denom = denom;
        d.c.out_color_space = J_COLOR_SPACE::JCS_RGB;
        unsafe { jpeg_start_decompress(&mut d.c) };
        let (w, h) = (d.c.output_width, d.c.output_height);
        let mut buf = vec![0u8; w as usize * h as usize * 3];
        while d.c.output_scanline < h {
            let off = d.c.output_scanline as usize * w as usize * 3;
            let mut rows = [unsafe { buf.as_mut_ptr().add(off) }];
            unsafe { jpeg_read_scanlines(&mut d.c, rows.as_mut_ptr(), 1) };
        }
        unsafe { jpeg_finish_decompress(&mut d.c) };
        Ok((buf, w, h, orient))
    })
}
