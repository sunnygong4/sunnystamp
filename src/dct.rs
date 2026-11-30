//! Orthonormal 8x8 DCT-II / DCT-III (the transform JPEG uses), in f32.
//! Only the handful of blocks under the watermark go through here.

use std::sync::OnceLock;

fn basis() -> &'static [[f32; 8]; 8] {
    static C: OnceLock<[[f32; 8]; 8]> = OnceLock::new();
    C.get_or_init(|| {
        let mut c = [[0f32; 8]; 8];
        for (u, row) in c.iter_mut().enumerate() {
            let s = if u == 0 { (1.0f64 / 8.0).sqrt() } else { 0.5 };
            for (x, v) in row.iter_mut().enumerate() {
                *v = (s * (((2 * x + 1) * u) as f64 * std::f64::consts::PI / 16.0).cos()) as f32;
            }
        }
        c
    })
}

/// Coefficients (natural order, already dequantised) -> samples (level-shifted, i.e. around 0).
pub fn idct(f: &[f32; 64], out: &mut [f32; 64]) {
    let c = basis();
    let mut t = [0f32; 64];
    for v in 0..8 {
        for x in 0..8 {
            let mut s = 0.0;
            for u in 0..8 {
                s += f[v * 8 + u] * c[u][x];
            }
            t[v * 8 + x] = s;
        }
    }
    for y in 0..8 {
        for x in 0..8 {
            let mut s = 0.0;
            for v in 0..8 {
                s += c[v][y] * t[v * 8 + x];
            }
            out[y * 8 + x] = s;
        }
    }
}

/// Samples (level-shifted) -> coefficients (natural order, not quantised).
pub fn fdct(p: &[f32; 64], out: &mut [f32; 64]) {
    let c = basis();
    let mut t = [0f32; 64];
    for y in 0..8 {
        for u in 0..8 {
            let mut s = 0.0;
            for x in 0..8 {
                s += p[y * 8 + x] * c[u][x];
            }
            t[y * 8 + u] = s;
        }
    }
    for v in 0..8 {
        for u in 0..8 {
            let mut s = 0.0;
            for y in 0..8 {
                s += c[v][y] * t[y * 8 + u];
            }
            out[v * 8 + u] = s;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut p = [0f32; 64];
        for (i, v) in p.iter_mut().enumerate() {
            *v = ((i * 37) % 255) as f32 - 128.0;
        }
        let (mut f, mut q) = ([0f32; 64], [0f32; 64]);
        fdct(&p, &mut f);
        idct(&f, &mut q);
        for i in 0..64 {
            assert!((p[i] - q[i]).abs() < 1e-3);
        }
        // DC of a flat block of 10 is 80 (8 * mean) in JPEG's scaling
        fdct(&[10.0; 64], &mut f);
        assert!((f[0] - 80.0).abs() < 1e-3);
    }
}
