//! Fast path for baseline JPEGs (what Lightroom, cameras and phones write).
//!
//! The entropy-coded data for every MCU row above the signature is copied byte-for-byte.
//! We Huffman-decode up to the first row the signature touches (only to find where it starts
//! in the bit stream and what the DC predictors are there), fully decode the rows from there
//! to the bottom, edit the blocks under the signature, and re-encode just that strip with the
//! file's own Huffman tables. Nothing above the strip is re-encoded.
//!
//! Anything unusual (progressive, arithmetic, restart markers, multi-scan, a Huffman symbol the
//! original tables lack...) returns `None` and the caller uses the libjpeg path instead.

use std::collections::HashMap;

use anyhow::{Result, bail};

use crate::jpeg::{Outcome, Stamped};
use crate::region::{self, Comp, Kind};
use crate::wm::Watermarks;
use crate::{Settings, VERSION, exif};

/// Zig-zag position -> natural (row-major) index.
const NAT: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21,
    28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61,
    54, 47, 55, 62, 63,
];

const LUT_BITS: u32 = 10;

/// "Not applicable, use libjpeg". With SUNNYSTAMP_DEBUG set, says where.
macro_rules! bail_out {
    () => {{
        if std::env::var_os("SUNNYSTAMP_DEBUG").is_some() {
            eprintln!("splice: fallback at splice.rs:{}", line!());
        }
        return Ok(None);
    }};
}

struct Huff {
    counts: [u8; 16],
    /// Fast lookup on the next LUT_BITS bits: (len << 8) | symbol, 0 = longer code.
    lut: Vec<u16>,
    maxcode: [i32; 18],
    mincode: [i32; 17],
    valptr: [i32; 17],
    vals: Vec<u8>,
    /// Encoder side: code and length per symbol (length 0 = symbol absent).
    code: [u16; 256],
    size: [u8; 256],
}

impl Huff {
    fn new(counts: &[u8], vals: &[u8]) -> Option<Self> {
        let mut h = Huff {
            counts: counts.try_into().ok()?,
            lut: vec![0; 1 << LUT_BITS],
            maxcode: [-1; 18],
            mincode: [0; 17],
            valptr: [0; 17],
            vals: vals.to_vec(),
            code: [0; 256],
            size: [0; 256],
        };
        let (mut code, mut k) = (0u32, 0usize);
        for l in 1..=16usize {
            let n = counts[l - 1] as usize;
            h.valptr[l] = k as i32;
            h.mincode[l] = code as i32;
            for _ in 0..n {
                let sym = *vals.get(k)?;
                if code >= (1 << l) {
                    return None;
                }
                h.code[sym as usize] = code as u16;
                h.size[sym as usize] = l as u8;
                if l as u32 <= LUT_BITS {
                    let shift = LUT_BITS - l as u32;
                    for j in 0..(1u32 << shift) {
                        h.lut[((code << shift) | j) as usize] = ((l as u16) << 8) | sym as u16;
                    }
                }
                code += 1;
                k += 1;
            }
            h.maxcode[l] = if n > 0 { code as i32 - 1 } else { -1 };
            code <<= 1;
        }
        Some(h)
    }
}

impl Huff {
    /// The same table plus `extra` symbols as 16-bit codes in the unused code space after the
    /// last existing code. Every existing code is unchanged, so data coded with the original
    /// table decodes the same with this one. The all-ones 16-bit code stays reserved.
    fn extended(&self, extra: &[u8]) -> Option<Huff> {
        let mut next = 0u32; // first free code at length 16
        for l in 0..16 {
            next += self.counts[l] as u32;
            if l < 15 {
                next <<= 1;
            }
        }
        let room = 0xFFFFu32.checked_sub(next)?;
        if extra.len() as u32 > room || self.counts[15] as usize + extra.len() > 255 || self.vals.len() + extra.len() > 256 {
            return None;
        }
        let mut counts = self.counts;
        counts[15] += extra.len() as u8;
        let mut vals = self.vals.clone();
        vals.extend_from_slice(extra);
        let h = Huff::new(&counts, &vals)?;
        for &v in &self.vals {
            if h.code[v as usize] != self.code[v as usize] || h.size[v as usize] != self.size[v as usize] {
                return None;
            }
        }
        Some(h)
    }

    /// DHT segment payload for this table: class/id byte, 16 counts, symbols.
    fn dht_payload(&self, class: usize, id: usize) -> Vec<u8> {
        let mut v = vec![((class << 4) | id) as u8];
        v.extend_from_slice(&self.counts);
        v.extend_from_slice(&self.vals);
        v
    }
}

struct Reader<'a> {
    d: &'a [u8],
    pos: usize,
    buf: u64,
    nbits: u32,
    /// Raw positions of the last 16 bytes loaded into `buf` (usize::MAX = past the end).
    ring: [usize; 16],
    nloaded: u64,
    /// Zero bytes fed after the data ran out.
    nfake: u64,
    eof: bool,
}

impl<'a> Reader<'a> {
    fn new(d: &'a [u8]) -> Self {
        Reader { d, pos: 0, buf: 0, nbits: 0, ring: [usize::MAX; 16], nloaded: 0, nfake: 0, eof: false }
    }

    #[inline]
    fn next_byte(&mut self) -> (u8, usize) {
        loop {
            if self.eof || self.pos >= self.d.len() {
                self.eof = true;
                return (0, usize::MAX);
            }
            let x = self.d[self.pos];
            if x != 0xFF {
                self.pos += 1;
                return (x, self.pos - 1);
            }
            match self.d.get(self.pos + 1) {
                Some(0) => {
                    self.pos += 2;
                    return (0xFF, self.pos - 2);
                }
                Some(0xFF) => self.pos += 1, // fill byte
                _ => {
                    self.eof = true; // a marker: feed zeros like libjpeg does
                    return (0, usize::MAX);
                }
            }
        }
    }

    #[inline]
    fn fill(&mut self) {
        while self.nbits <= 56 {
            let (b, raw) = self.next_byte();
            self.ring[(self.nloaded & 15) as usize] = raw;
            self.nloaded += 1;
            self.nfake += (raw == usize::MAX) as u64;
            self.buf |= (b as u64) << (56 - self.nbits);
            self.nbits += 8;
        }
    }

    #[inline]
    fn peek(&self, n: u32) -> u32 {
        (self.buf >> (64 - n)) as u32
    }

    #[inline]
    fn consume(&mut self, n: u32) {
        self.buf <<= n;
        self.nbits -= n;
    }

    #[inline]
    fn bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let v = self.peek(n);
        self.consume(n);
        v
    }

    #[inline]
    fn decode(&mut self, h: &Huff) -> Result<u8> {
        let e = h.lut[self.peek(LUT_BITS) as usize];
        if e != 0 {
            self.consume((e >> 8) as u32);
            return Ok(e as u8);
        }
        let p16 = self.peek(16) as i32;
        for l in LUT_BITS as usize + 1..=16 {
            let code = p16 >> (16 - l);
            if code <= h.maxcode[l] {
                self.consume(l as u32);
                return Ok(h.vals[(h.valptr[l] + code - h.mincode[l]) as usize]);
            }
        }
        bail!("corrupt Huffman data")
    }

    /// At the end of a restart segment: drop leftover padding bits and step over the RSTn
    /// marker. False if no marker is there (corrupt file).
    fn restart(&mut self) -> bool {
        if self.overread() {
            return false;
        }
        self.buf = 0;
        self.nbits = 0;
        self.nloaded = 0;
        self.nfake = 0;
        self.eof = false;
        while self.d.get(self.pos) == Some(&0xFF) && self.d.get(self.pos + 1) == Some(&0xFF) {
            self.pos += 1;
        }
        match (self.d.get(self.pos), self.d.get(self.pos + 1)) {
            (Some(0xFF), Some(m)) if (0xD0..=0xD7).contains(m) => {
                self.pos += 2;
                true
            }
            _ => false,
        }
    }

    /// True if more bits were consumed than the data had (truncated/corrupt segment).
    fn overread(&self) -> bool {
        self.nloaded * 8 - self.nbits as u64 > (self.nloaded - self.nfake) * 8
    }

    /// Raw byte index holding the next unread bit, and how many of its bits are already used.
    fn position(&self) -> Option<(usize, u32)> {
        let consumed = self.nloaded * 8 - self.nbits as u64;
        let (k, bit) = (consumed / 8, (consumed % 8) as u32);
        if k == self.nloaded {
            return Some((self.pos, 0));
        }
        let raw = self.ring[(k & 15) as usize];
        (raw != usize::MAX).then_some((raw, bit))
    }
}

#[inline]
fn extend(v: u32, s: u32) -> i32 {
    if v < (1 << (s - 1)) { v as i32 - (1 << s) + 1 } else { v as i32 }
}

fn decode_block(r: &mut Reader, dc: &Huff, ac: &Huff, pred: &mut i32, o: &mut [i16; 64]) -> Result<()> {
    *o = [0; 64];
    if r.nbits < 32 {
        r.fill();
    }
    let s = r.decode(dc)? as u32;
    if s > 15 {
        bail!("bad DC size");
    }
    if s > 0 {
        *pred += extend(r.bits(s), s);
    }
    o[0] = *pred as i16;
    let mut k = 1;
    while k < 64 {
        if r.nbits < 32 {
            r.fill();
        }
        let rs = r.decode(ac)?;
        let (run, sz) = ((rs >> 4) as usize, (rs & 15) as u32);
        if sz == 0 {
            if run == 15 {
                k += 16;
                continue;
            }
            break;
        }
        k += run;
        if k > 63 {
            bail!("bad AC run");
        }
        o[NAT[k]] = extend(r.bits(sz), sz) as i16;
        k += 1;
    }
    Ok(())
}

struct Writer {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Writer {
    #[inline]
    fn put(&mut self, code: u32, len: u32) {
        if len == 0 {
            return;
        }
        self.acc = (self.acc << len) | (code as u64 & ((1u64 << len) - 1));
        self.n += len;
        while self.n >= 8 {
            self.n -= 8;
            let b = (self.acc >> self.n) as u8;
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0);
            }
        }
    }

    fn finish(&mut self) {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put((1 << pad) - 1, pad);
        }
    }
}

#[inline]
fn mag(v: i32) -> (u32, u32) {
    let s = 32 - v.unsigned_abs().leading_zeros();
    let bits = if v < 0 { (v - 1) as u32 } else { v as u32 };
    (s, bits & ((1u32 << s) - 1))
}

struct Missing;

#[inline]
fn emit(w: &mut Writer, h: &Huff, sym: u8) -> Result<(), Missing> {
    let sz = h.size[sym as usize];
    if sz == 0 {
        return Err(Missing);
    }
    w.put(h.code[sym as usize] as u32, sz as u32);
    Ok(())
}

fn encode_block(w: &mut Writer, b: &[i16; 64], pred: &mut i32, dc: &Huff, ac: &Huff) -> Result<(), Missing> {
    let diff = b[0] as i32 - *pred;
    *pred = b[0] as i32;
    let (s, bits) = mag(diff);
    emit(w, dc, s as u8)?;
    w.put(bits, s);
    let mut run = 0u32;
    for k in 1..64 {
        let v = b[NAT[k]] as i32;
        if v == 0 {
            run += 1;
            continue;
        }
        while run > 15 {
            emit(w, ac, 0xF0)?;
            run -= 16;
        }
        let (s, bits) = mag(v);
        emit(w, ac, ((run << 4) | s) as u8)?;
        w.put(bits, s);
        run = 0;
    }
    if run > 0 {
        emit(w, ac, 0x00)?;
    }
    Ok(())
}

/// Offset just past the k-th RST marker (1-based), scanning back from the end. RST markers
/// can't occur inside entropy data (0xFF there is always followed by 0x00), so a byte scan is
/// exact. Also checks the RSTn numbering on the way.
fn find_restart(data: &[u8], k: usize, nmarkers: usize) -> Option<usize> {
    let mut j = nmarkers;
    let mut i = data.len();
    while i >= 2 && j >= k {
        i -= 1;
        if data[i - 1] == 0xFF && (0xD0..=0xD7).contains(&data[i]) {
            if (data[i] - 0xD0) as usize != (j - 1) % 8 {
                return None;
            }
            if j == k {
                return Some(i + 1);
            }
            j -= 1;
            i -= 1;
        }
    }
    None
}

/// Least-squares re-quantisation of one block's AC coefficients, constrained so that every
/// (run, size) symbol, ZRL and EOB it needs exists in `ac`. `x` holds the unrounded
/// coefficients (natural order). Dynamic programme over zig-zag position x current zero run.
/// Returns the pixel-domain squared error added versus plain rounding, None if impossible.
fn fit_ac(b: &mut [i16; 64], x: &[f32; 64], ac: &Huff, q: &[u16; 64]) -> Option<f64> {
    const INF: f64 = f64::INFINITY;
    let has = |sym: usize| ac.size[sym] != 0;
    let base: f64 = (1..64)
        .map(|k| ((x[NAT[k]] - b[NAT[k]] as f32) as f64 * q[NAT[k]] as f64).powi(2))
        .sum();
    // cost[r]: best error so far with a current run of r zeros
    let mut cost = [INF; 64];
    cost[0] = 0.0;
    // back[k][r]: (previous run, value placed at k) for the best path ending in run r
    let mut back = vec![[(0u8, 0i16); 64]; 64];
    for k in 1..64 {
        let xi = x[NAT[k]] as f64;
        let w = (q[NAT[k]] as f64).powi(2);
        let mut next = [INF; 64];
        for r in 0..k {
            let c0 = cost[r];
            if c0 == INF {
                continue;
            }
            let cz = c0 + xi * xi * w;
            if cz < next[r + 1] {
                next[r + 1] = cz;
                back[k][r + 1] = (r as u8, 0);
            }
            if r >= 16 && !has(0xF0) {
                continue;
            }
            let rr = r % 16;
            for s in 1..=10usize {
                if !has((rr << 4) | s) {
                    continue;
                }
                let (lo, hi) = ((1i32 << (s - 1)) as f64, ((1i32 << s) - 1) as f64);
                let m = xi.abs().round().clamp(lo, hi);
                let v = if xi < 0.0 { -m } else { m };
                let c = c0 + (xi - v).powi(2) * w;
                if c < next[0] {
                    next[0] = c;
                    back[k][0] = (r as u8, v as i16);
                }
            }
        }
        cost = next;
    }
    // a trailing run of zeros needs EOB
    let mut best = (cost[0], 0usize);
    if has(0x00) {
        for (r, &c) in cost.iter().enumerate().skip(1) {
            if c < best.0 {
                best = (c, r);
            }
        }
    }
    if best.0 == INF {
        return None;
    }
    let mut r = best.1;
    for k in (1..64).rev() {
        let (pr, v) = back[k][r];
        b[NAT[k]] = v;
        r = pr as usize;
    }
    Some((best.0 - base).max(0.0))
}

/// Pick DC values for edited blocks so their own DC difference and the next unedited block's
/// difference both have codes. `seq` = this component's blocks in stream order with
/// predictor-reset flags. Adds each change's error to `err`; returns how many changed.
#[allow(clippy::too_many_arguments)]
fn fit_dc(
    blocks: &mut [[i16; 64]],
    edited: &HashMap<usize, [f32; 64]>,
    seq: &[(usize, bool)],
    pred0: i32,
    dc: &Huff,
    q0: u16,
    err: &mut HashMap<usize, f64>,
) -> Option<usize> {
    let has = |diff: i32| dc.size[mag(diff).0 as usize] != 0;
    let mut pred = pred0;
    let mut changed = 0;
    for (n, &(i, reset)) in seq.iter().enumerate() {
        if reset {
            pred = 0;
        }
        if let Some(x) = edited.get(&i) {
            let want = blocks[i][0] as i32;
            let next = seq.get(n + 1).filter(|&&(j, rs)| !rs && !edited.contains_key(&j)).map(|&(j, _)| blocks[j][0] as i32);
            let ok = |v: i32| has(v - pred) && next.is_none_or(|nx| has(nx - v));
            if !ok(want) {
                let v = (1..=1024).flat_map(|d| [want - d, want + d]).find(|&v| (-2047..=2047).contains(&v) && ok(v))?;
                *err.entry(i).or_default() += ((v as f64 - x[0] as f64) * q0 as f64).powi(2);
                blocks[i][0] = v as i16;
                changed += 1;
            }
        }
        pred = blocks[i][0] as i32;
    }
    Some(changed)
}

/// Report every Huffman symbol `encode_block` would emit for this block (is_ac, symbol).
fn block_symbols(b: &[i16; 64], pred: &mut i32, mut f: impl FnMut(bool, u8)) {
    f(false, mag(b[0] as i32 - *pred).0 as u8);
    *pred = b[0] as i32;
    let mut run = 0u32;
    for k in 1..64 {
        let v = b[NAT[k]] as i32;
        if v == 0 {
            run += 1;
            continue;
        }
        while run > 15 {
            f(true, 0xF0);
            run -= 16;
        }
        f(true, ((run << 4) | mag(v).0) as u8);
        run = 0;
    }
    if run > 0 {
        f(true, 0x00);
    }
}

struct FrameComp {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
}

struct ScanComp {
    /// Index into the frame's component list.
    ci: usize,
    td: usize,
    ta: usize,
}

/// Try the splice path. `None` means "not applicable, use the libjpeg path".
pub fn try_stamp(input: &[u8], wms: &Watermarks, s: &Settings, force: bool) -> Option<Outcome> {
    if s.exact || std::env::var_os("SUNNYSTAMP_NO_SPLICE").is_some() {
        return None;
    }
    match stamp(input, wms, s, force) {
        Ok(o) => o,
        Err(e) => {
            if std::env::var_os("SUNNYSTAMP_DEBUG").is_some() {
                eprintln!("splice: fallback: {e:#}");
            }
            None
        }
    }
}

fn be16(d: &[u8], i: usize) -> Option<usize> {
    Some(u16::from_be_bytes([*d.get(i)?, *d.get(i + 1)?]) as usize)
}

fn stamp(d: &[u8], wms: &Watermarks, s: &Settings, force: bool) -> Result<Option<Outcome>> {
    // ---- parse everything up to the start of scan
    if d.len() < 4 || d[0] != 0xFF || d[1] != 0xD8 {
        bail_out!();
    }
    let mut qt: [Option<[u16; 64]>; 4] = [None; 4];
    let mut dht: [[Option<Huff>; 4]; 2] = Default::default();
    let mut frame: Vec<FrameComp> = Vec::new();
    let (mut iw, mut ih) = (0u32, 0u32);
    let mut orient = 1u8;
    let mut already = false;
    let mut adobe: Option<u8> = None;
    let mut jfif = false;
    let mut scan: Vec<ScanComp> = Vec::new();
    let mut restart = 0usize;
    let (sos_pos, data_start);
    let mut i = 2;
    loop {
        if i + 4 > d.len() || d[i] != 0xFF {
            bail_out!();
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
        let Some(len) = be16(d, i + 2) else { bail_out!() };
        let Some(seg) = d.get(i + 4..i + 2 + len) else { bail_out!() };
        match m {
            0xC0 | 0xC1 => {
                if seg.len() < 6 || seg[0] != 8 {
                    bail_out!();
                }
                ih = be16(seg, 1).unwrap() as u32;
                iw = be16(seg, 3).unwrap() as u32;
                let n = seg[5] as usize;
                for k in 0..n {
                    let Some(c) = seg.get(6 + k * 3..9 + k * 3) else { bail_out!() };
                    frame.push(FrameComp { id: c[0], h: (c[1] >> 4) as usize, v: (c[1] & 15) as usize, tq: (c[2] & 3) as usize });
                }
            }
            0xC2..=0xCF if m != 0xC4 && m != 0xC8 && m != 0xCC => bail_out!(),
            0xC4 => {
                let mut j = 0;
                while j + 17 <= seg.len() {
                    let (tc, th) = ((seg[j] >> 4) as usize, (seg[j] & 15) as usize);
                    let counts = &seg[j + 1..j + 17];
                    let n: usize = counts.iter().map(|&c| c as usize).sum();
                    let Some(vals) = seg.get(j + 17..j + 17 + n) else { bail_out!() };
                    if tc > 1 || th > 3 {
                        bail_out!();
                    }
                    let Some(h) = Huff::new(counts, vals) else { bail_out!() };
                    dht[tc][th] = Some(h);
                    j += 17 + n;
                }
            }
            0xDB => {
                let mut j = 0;
                while j < seg.len() {
                    let (pq, tq) = (seg[j] >> 4, (seg[j] & 15) as usize);
                    let n = if pq == 0 { 64 } else { 128 };
                    let Some(t) = seg.get(j + 1..j + 1 + n) else { bail_out!() };
                    if tq > 3 {
                        bail_out!();
                    }
                    let mut q = [0u16; 64];
                    for k in 0..64 {
                        q[NAT[k]] = if pq == 0 { t[k] as u16 } else { u16::from_be_bytes([t[2 * k], t[2 * k + 1]]) };
                    }
                    qt[tq] = Some(q);
                    j += 1 + n;
                }
            }
            0xDD => restart = be16(seg, 0).unwrap_or(0),
            0xDC => bail_out!(),
            0xE0 if seg.starts_with(b"JFIF\0") => jfif = true,
            0xE1 => {
                if let Some(o) = exif::orientation_from_app1(seg) {
                    orient = o;
                }
            }
            0xEE if seg.starts_with(b"Adobe") && seg.len() >= 12 => adobe = Some(seg[11]),
            0xFE if crate::is_stamp_comment(seg) => already = true,
            0xDA => {
                let ns = *seg.first().unwrap_or(&0) as usize;
                if seg.len() < 1 + ns * 2 + 3 {
                    bail_out!();
                }
                for k in 0..ns {
                    let (id, t) = (seg[1 + k * 2], seg[2 + k * 2]);
                    let Some(ci) = frame.iter().position(|f| f.id == id) else { bail_out!() };
                    scan.push(ScanComp { ci, td: (t >> 4) as usize, ta: (t & 15) as usize });
                }
                let p = 1 + ns * 2;
                if seg[p] != 0 || seg[p + 1] != 63 || seg[p + 2] != 0 {
                    bail_out!();
                }
                sos_pos = i;
                data_start = i + 2 + len;
                break;
            }
            _ => {}
        }
        i += 2 + len;
    }

    if already && !force {
        return Ok(Some(Outcome::AlreadyStamped));
    }
    let nf = frame.len();
    if iw == 0 || ih == 0 || !(nf == 1 || nf == 3) || scan.len() != nf {
        bail_out!();
    }
    if scan.iter().any(|sc| sc.td > 3 || sc.ta > 3 || dht[0][sc.td].is_none() || dht[1][sc.ta].is_none()) {
        bail_out!();
    }
    if frame.iter().any(|f| f.h == 0 || f.v == 0 || f.h > 4 || f.v > 4 || qt[f.tq].is_none()) {
        bail_out!();
    }
    let kind = if nf == 1 {
        Kind::Gray
    } else {
        match adobe {
            Some(0) => Kind::Rgb,
            Some(_) => Kind::Ycc,
            None if jfif => Kind::Ycc,
            None if frame.iter().map(|f| f.id).eq([b'R', b'G', b'B']) => Kind::Rgb,
            None => Kind::Ycc,
        }
    };

    // ---- block geometry (as libjpeg computes it)
    let maxh = frame.iter().map(|f| f.h).max().unwrap();
    let maxv = frame.iter().map(|f| f.v).max().unwrap();
    let comps: Vec<Comp> = frame
        .iter()
        .map(|f| {
            let cw = (iw as usize * f.h).div_ceil(maxh);
            let ch = (ih as usize * f.v).div_ceil(maxv);
            Comp { h: f.h, v: f.v, q: qt[f.tq].unwrap(), wib: cw.div_ceil(8), hib: ch.div_ceil(8) }
        })
        .collect();
    let blocks_total: usize = comps.iter().map(|c| c.wib * c.hib).sum();
    let Some(reg) = region::region(wms, s, iw, ih, orient, maxh, maxv) else { bail_out!() };

    let interleaved = nf > 1;
    // MCU grid; for a single-component scan an "MCU" is one block of that component.
    let (mcux, mcuy, r0) = if interleaved {
        ((iw as usize).div_ceil(8 * maxh), (ih as usize).div_ceil(8 * maxv), reg.ry0 as usize / (8 * maxv))
    } else {
        (comps[0].wib, comps[0].hib, reg.ry0 as usize / 8)
    };
    let total = mcux * mcuy;

    // Entropy data ends at EOI (anything after it, e.g. trailing junk, is dropped).
    let eoi = (data_start..d.len().saturating_sub(1)).rev().find(|&k| d[k] == 0xFF && d[k + 1] == 0xD9).unwrap_or(d.len());
    let data = &d[data_start..eoi];

    // Where re-encoding starts (MCU index m0) and where in the data that is.
    // With restart markers (Lightroom puts one per MCU row) we jump straight to the restart
    // segment holding row r0 by scanning back from the end; no Huffman decoding above it.
    let (m0, seg_off) = if restart > 0 {
        let k = r0 * mcux / restart;
        let nmarkers = total.div_ceil(restart) - 1;
        let off = if k == 0 { Some(0) } else { find_restart(data, k, nmarkers) };
        let Some(off) = off else { bail_out!() };
        (k * restart, off)
    } else {
        (r0 * mcux, 0)
    };
    let rt = m0 / mcux; // first MCU row held in memory

    // Blocks per MCU per frame component, and the tail's block grid.
    let (bh, bv): (Vec<usize>, Vec<usize>) =
        if interleaved { (comps.iter().map(|c| c.h).collect(), comps.iter().map(|c| c.v).collect()) } else { (vec![1], vec![1]) };
    let tail_cols: Vec<usize> = (0..nf).map(|c| mcux * bh[c]).collect();
    let tail_row0: Vec<usize> = (0..nf).map(|c| rt * bv[c]).collect();
    let mut tail: Vec<Vec<[i16; 64]>> = (0..nf).map(|c| vec![[0; 64]; tail_cols[c] * (mcuy - rt) * bv[c]]).collect();

    // ---- decode
    let mut r = Reader::new(&data[seg_off..]);
    let mut preds = [0i32; 4];
    let mut scratch = [0i16; 64];
    if restart == 0 {
        // No resync points: skim (decode and discard) everything above the strip.
        for _ in 0..m0 {
            for sc in &scan {
                let (dc, ac) = (dht[0][sc.td].as_ref().unwrap(), dht[1][sc.ta].as_ref().unwrap());
                for _ in 0..bh[sc.ci] * bv[sc.ci] {
                    decode_block(&mut r, dc, ac, &mut preds[sc.ci], &mut scratch)?;
                }
            }
        }
    }
    let Some((cut_rel, cut_bits)) = r.position() else { bail_out!() };
    let cut = seg_off + cut_rel;
    let preds_at_cut = preds;
    for m in m0..total {
        if restart > 0 && m > m0 && m % restart == 0 {
            if !r.restart() {
                bail_out!();
            }
            preds = [0; 4];
        }
        let (mx, my) = (m % mcux, m / mcux - rt);
        for sc in &scan {
            let c = sc.ci;
            let (dc, ac) = (dht[0][sc.td].as_ref().unwrap(), dht[1][sc.ta].as_ref().unwrap());
            for vi in 0..bv[c] {
                for hi in 0..bh[c] {
                    let (bx, by) = (mx * bh[c] + hi, my * bv[c] + vi);
                    decode_block(&mut r, dc, ac, &mut preds[c], &mut tail[c][by * tail_cols[c] + bx])?;
                }
            }
        }
    }
    if r.overread() {
        bail_out!(); // read past the end of the data: truncated file
    }

    // ---- edit
    let edit = region::apply(&comps, kind, iw, ih, orient, &reg, wms, s, |c, bx, by| {
        tail[c][(by - tail_row0[c]) * tail_cols[c] + bx]
    })?;
    // per component: tail index -> unrounded coefficients of the edited blocks
    let mut ideal: Vec<HashMap<usize, [f32; 64]>> = vec![HashMap::new(); nf];
    for (c, list) in edit.blocks.iter().enumerate() {
        for e in list {
            let i = (e.by - tail_row0[c]) * tail_cols[c] + e.bx;
            tail[c][i] = e.q;
            ideal[c].insert(i, e.ideal);
        }
    }

    // ---- make the strip expressible with the file's Huffman tables
    // Encode order per component, with "predictor resets here" flags (restart boundaries).
    let mut seqs: Vec<Vec<(usize, bool)>> = vec![Vec::new(); nf];
    {
        let mut reset = vec![false; nf];
        for m in m0..total {
            if restart > 0 && m > m0 && m % restart == 0 {
                reset.fill(true);
            }
            let (mx, my) = (m % mcux, m / mcux - rt);
            for sc in &scan {
                let c = sc.ci;
                for vi in 0..bv[c] {
                    for hi in 0..bh[c] {
                        let i = (my * bv[c] + vi) * tail_cols[c] + mx * bh[c] + hi;
                        seqs[c].push((i, std::mem::take(&mut reset[c])));
                    }
                }
            }
        }
    }
    let gather = |tail: &Vec<Vec<[i16; 64]>>, dht: &[[Option<Huff>; 4]; 2]| -> [[Vec<u8>; 4]; 2] {
        let mut missing: [[Vec<u8>; 4]; 2] = Default::default();
        for sc in &scan {
            let c = sc.ci;
            let (dc, ac) = (dht[0][sc.td].as_ref().unwrap(), dht[1][sc.ta].as_ref().unwrap());
            let mut pred = preds_at_cut[c];
            for &(i, reset) in &seqs[c] {
                if reset {
                    pred = 0;
                }
                block_symbols(&tail[c][i], &mut pred, |is_ac, sym| {
                    let (h, list) = if is_ac { (ac, &mut missing[1][sc.ta]) } else { (dc, &mut missing[0][sc.td]) };
                    if h.size[sym as usize] == 0 && !list.contains(&sym) {
                        list.push(sym);
                    }
                });
            }
        }
        missing
    };

    // 1) Add missing codes where the table has free code space (exact, no loss).
    let mut dht_extra = Vec::new();
    let mut missing = gather(&tail, &dht);
    for class in 0..2 {
        for id in 0..4 {
            if missing[class][id].is_empty() {
                continue;
            }
            missing[class][id].sort_unstable();
            if let Some(h) = dht[class][id].as_ref().unwrap().extended(&missing[class][id]) {
                dht_extra.extend(h.dht_payload(class, id));
                dht[class][id] = Some(h);
                missing[class][id].clear();
            }
        }
    }
    // 2) Full tables: re-code the edited blocks with the least error the table allows, and
    //    send the file down the exact path if any block would drift visibly.
    const MAX_BLOCK_SSE: f64 = 64.0 * 2.0 * 2.0; // RMS 2 levels over the 8x8 block
    let mut adjusted = 0usize;
    for sc in &scan {
        let c = sc.ci;
        let (dc, ac) = (dht[0][sc.td].as_ref().unwrap(), dht[1][sc.ta].as_ref().unwrap());
        let mut err: HashMap<usize, f64> = HashMap::new();
        if !missing[1][sc.ta].is_empty() {
            for (&i, x) in &ideal[c] {
                let mut ok = true;
                block_symbols(&tail[c][i], &mut 0, |is_ac, sym| ok &= !is_ac || ac.size[sym as usize] != 0);
                if !ok {
                    let Some(e) = fit_ac(&mut tail[c][i], x, ac, &comps[c].q) else { bail_out!() };
                    *err.entry(i).or_default() += e;
                    adjusted += 1;
                }
            }
        }
        if !missing[0][sc.td].is_empty() {
            let Some(n) = fit_dc(&mut tail[c], &ideal[c], &seqs[c], preds_at_cut[c], dc, comps[c].q[0], &mut err) else {
                bail_out!()
            };
            adjusted += n;
        }
        if err.values().any(|&e| e > MAX_BLOCK_SSE) {
            bail_out!();
        }
    }
    if gather(&tail, &dht).iter().flatten().any(|m| !m.is_empty()) {
        bail_out!();
    }
    if std::env::var_os("SUNNYSTAMP_DEBUG").is_some() && adjusted > 0 {
        eprintln!("splice: re-coded {adjusted} block(s) to fit the Huffman tables");
    }

    // ---- write: header + COM, untouched entropy bytes, re-encoded strip, EOI
    let mut w = Writer { out: Vec::with_capacity(d.len() + 4096), acc: 0, n: 0 };
    w.out.extend_from_slice(&d[..sos_pos]);
    let tag = format!("SunnyStamp {VERSION} ({} ink)", edit.ink.name());
    w.out.extend_from_slice(&[0xFF, 0xFE]);
    w.out.extend_from_slice(&((tag.len() + 2) as u16).to_be_bytes());
    w.out.extend_from_slice(tag.as_bytes());
    if !dht_extra.is_empty() {
        // Redefine the extended tables; the last definition before SOS is the one in force.
        w.out.extend_from_slice(&[0xFF, 0xC4]);
        w.out.extend_from_slice(&((dht_extra.len() + 2) as u16).to_be_bytes());
        w.out.extend_from_slice(&dht_extra);
    }
    w.out.extend_from_slice(&d[sos_pos..data_start + cut]);
    if cut_bits > 0 {
        w.put((data[cut] >> (8 - cut_bits)) as u32, cut_bits);
    }
    let mut preds = preds_at_cut;
    for m in m0..total {
        if restart > 0 && m > m0 && m % restart == 0 {
            w.finish();
            w.out.extend_from_slice(&[0xFF, 0xD0 + ((m / restart - 1) % 8) as u8]);
            preds = [0; 4];
        }
        let (mx, my) = (m % mcux, m / mcux - rt);
        for sc in &scan {
            let c = sc.ci;
            let (dc, ac) = (dht[0][sc.td].as_ref().unwrap(), dht[1][sc.ta].as_ref().unwrap());
            for vi in 0..bv[c] {
                for hi in 0..bh[c] {
                    let (bx, by) = (mx * bh[c] + hi, my * bv[c] + vi);
                    if encode_block(&mut w, &tail[c][by * tail_cols[c] + bx], &mut preds[c], dc, ac).is_err() {
                        bail_out!(); // a symbol the original tables can't express
                    }
                }
            }
        }
    }
    w.finish();
    w.out.extend_from_slice(&[0xFF, 0xD9]);

    Ok(Some(Outcome::Stamped(Stamped {
        data: w.out,
        ink: edit.ink,
        bg: edit.bg,
        width: iw,
        height: ih,
        blocks_changed: edit.changed(),
        blocks_total,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnitude_categories() {
        assert_eq!(mag(0), (0, 0));
        assert_eq!(mag(1), (1, 1));
        assert_eq!(mag(-1), (1, 0));
        assert_eq!(mag(-3), (2, 0));
        assert_eq!(mag(5), (3, 5));
        for v in [-1023, -77, -2, 2, 99, 1023] {
            let (s, b) = mag(v);
            assert_eq!(extend(b, s), v);
        }
    }

    #[test]
    fn extending_keeps_existing_codes() {
        // lengths: 2 codes of 2 bits, 3 of 3 bits -> codes 00 01 100 101 110, free: 111...
        let mut counts = [0u8; 16];
        counts[1] = 2;
        counts[2] = 3;
        let h = Huff::new(&counts, &[1, 2, 3, 4, 5]).unwrap();
        let e = h.extended(&[9, 7]).unwrap();
        for v in 1..=5 {
            assert_eq!((h.code[v], h.size[v]), (e.code[v], e.size[v]));
        }
        assert_eq!(e.size[9], 16);
        assert_eq!(e.code[9], 0b1110_0000_0000_0000);
        assert_eq!(e.code[7], 0b1110_0000_0000_0001);
        // a full table (no free code space) can't be extended
        let mut full = [0u8; 16];
        full[0] = 1;
        full[15] = 0;
        let f = Huff::new(&full, &[0]).unwrap();
        assert!(f.extended(&[1]).is_some()); // '1' prefix is free
    }

    #[test]
    fn bit_writer_stuffs_ff() {
        let mut w = Writer { out: Vec::new(), acc: 0, n: 0 };
        w.put(0xFF, 8);
        w.put(0b101, 3);
        w.finish();
        assert_eq!(w.out, vec![0xFF, 0x00, 0b1011_1111]);
    }
}
