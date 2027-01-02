//! Pillow's `Image.resize` (libImaging/Resample.c) for 8-bit RGB, bit-exact (spec §4.1),
//! and the float antialiased weights torch uses for hayai's position-table resize.

use crate::image::Rgb;

const PRECISION_BITS: u32 = 22;

/// Resampling filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    /// `Image.BILINEAR` (triangle, support 1).
    Bilinear,
    /// `Image.BICUBIC` (a = −0.5, support 2).
    Bicubic,
}

impl Filter {
    fn support(self) -> f64 {
        match self {
            Filter::Bilinear => 1.0,
            Filter::Bicubic => 2.0,
        }
    }

    fn kernel(self, x: f64) -> f64 {
        let x = x.abs();
        match self {
            Filter::Bilinear => {
                if x < 1.0 {
                    1.0 - x
                } else {
                    0.0
                }
            }
            Filter::Bicubic => {
                const A: f64 = -0.5;
                if x < 1.0 {
                    ((A + 2.0) * x - (A + 3.0)) * x * x + 1.0
                } else if x < 2.0 {
                    (((x - 5.0) * x + 8.0) * x - 4.0) * A
                } else {
                    0.0
                }
            }
        }
    }
}

/// Per output index: `(xmin, count, normalised f64 weights)` — Pillow's `precompute_coeffs`
/// for the whole-image box.
pub(crate) fn coeffs(in_size: usize, out_size: usize, filter: Filter) -> Vec<(usize, Vec<f64>)> {
    let scale = in_size as f64 / out_size as f64;
    let fs = scale.max(1.0);
    let support = filter.support() * fs;
    let ss = 1.0 / fs;
    (0..out_size)
        .map(|xx| {
            let center = (xx as f64 + 0.5) * scale;
            // C `(int)` truncates toward zero, then clamps
            let xmin = ((center - support + 0.5) as i64).max(0) as usize;
            let xmax = ((center + support + 0.5) as i64).min(in_size as i64) as usize;
            let n = xmax.saturating_sub(xmin);
            let mut k: Vec<f64> = (0..n)
                .map(|x| filter.kernel((x as f64 + xmin as f64 - center + 0.5) * ss))
                .collect();
            let ww: f64 = k.iter().sum();
            if ww != 0.0 {
                for v in &mut k {
                    *v /= ww;
                }
            }
            (xmin, k)
        })
        .collect()
}

/// Flattened fixed-point filter table: `(bounds, weights)` where each output index has
/// `(xmin, start, len)` indexing into `weights`. Two allocations total instead of one
/// `Vec<f64>` + one `Vec<i32>` per output coordinate.
struct FixedTable {
    bounds: Vec<(usize, usize, usize)>,
    weights: Vec<i32>,
}

fn fixed_table(in_size: usize, out_size: usize, filter: Filter) -> FixedTable {
    let scale = in_size as f64 / out_size as f64;
    let fs = scale.max(1.0);
    let support = filter.support() * fs;
    let ss = 1.0 / fs;
    let max_k = (support.ceil() as usize) * 2 + 2;
    let one = f64::from(1u32 << PRECISION_BITS);
    let mut bounds = Vec::with_capacity(out_size);
    let mut weights = Vec::with_capacity(out_size * max_k.min(in_size.max(1)));
    let mut scratch: Vec<f64> = Vec::with_capacity(max_k);
    for xx in 0..out_size {
        let center = (xx as f64 + 0.5) * scale;
        // C `(int)` truncates toward zero, then clamps
        let xmin = ((center - support + 0.5) as i64).max(0) as usize;
        let xmax = ((center + support + 0.5) as i64).min(in_size as i64) as usize;
        let n = xmax.saturating_sub(xmin);
        scratch.clear();
        let mut ww = 0.0f64;
        for x in 0..n {
            let v = filter.kernel((x as f64 + xmin as f64 - center + 0.5) * ss);
            scratch.push(v);
            ww += v;
        }
        let start = weights.len();
        if ww != 0.0 {
            for &v in &scratch {
                let vn = v / ww;
                let q = if vn < 0.0 {
                    (-0.5 + vn * one) as i32
                } else {
                    (0.5 + vn * one) as i32
                };
                weights.push(q);
            }
        } else {
            for &v in &scratch {
                let q = if v < 0.0 {
                    (-0.5 + v * one) as i32
                } else {
                    (0.5 + v * one) as i32
                };
                weights.push(q);
            }
        }
        bounds.push((xmin, start, n));
    }
    FixedTable { bounds, weights }
}

#[inline]
fn clip8(v: i64) -> u8 {
    let shifted = v >> PRECISION_BITS;
    shifted.clamp(0, 255) as u8
}

/// `img.resize((out_w, out_h), filter)` for an RGB image, as Pillow 12 computes it.
pub fn resize(img: &Rgb, out_w: usize, out_h: usize, filter: Filter) -> Rgb {
    let (in_w, in_h) = (img.width, img.height);
    if out_w == in_w && out_h == in_h {
        return img.clone();
    }
    if out_w == 0 || out_h == 0 {
        return Rgb::new(out_w, out_h);
    }
    let need_h = out_w != in_w;
    let need_v = out_h != in_h;
    let half = 1i64 << (PRECISION_BITS - 1);

    let mut vt = if need_v {
        Some(fixed_table(in_h, out_h, filter))
    } else {
        None
    };

    let cur: Option<Rgb> = if need_h {
        let hz = fixed_table(in_w, out_w, filter);
        // Only resize the rows the vertical pass will actually read.
        let (first, rows) = if let Some(vt) = vt.as_mut() {
            let first = vt.bounds[0].0;
            let last_b = vt.bounds[out_h - 1];
            let last = last_b.0 + last_b.2;
            for b in &mut vt.bounds {
                b.0 -= first;
            }
            (first, last - first)
        } else {
            (0, in_h)
        };
        let mut cur = Rgb::new(out_w, rows);
        let half32 = half as i32;
        for y in 0..rows {
            let srow = img.data[(y + first) * in_w * 3..(y + first + 1) * in_w * 3]
                .as_chunks::<3>()
                .0;
            let drow = cur.data[y * out_w * 3..(y + 1) * out_w * 3]
                .as_chunks_mut::<3>()
                .0;
            for (dpx, &(xmin, start, len)) in drow.iter_mut().zip(&hz.bounds) {
                let mut a0 = half32;
                let mut a1 = half32;
                let mut a2 = half32;
                let ks = &hz.weights[start..start + len];
                let spx = &srow[xmin..xmin + len];
                for (&w, p) in ks.iter().zip(spx) {
                    a0 += i32::from(p[0]) * w;
                    a1 += i32::from(p[1]) * w;
                    a2 += i32::from(p[2]) * w;
                }
                dpx[0] = clip8(i64::from(a0));
                dpx[1] = clip8(i64::from(a1));
                dpx[2] = clip8(i64::from(a2));
            }
        }
        Some(cur)
    } else {
        None
    };

    if !need_v {
        return cur.unwrap_or_else(|| img.clone());
    }
    let vt = vt.expect("need_v implies vt");
    let src: &Rgb = cur.as_ref().unwrap_or(img);
    let w = src.width;
    let row_bytes = w * 3;
    let mut out = Rgb::new(w, out_h);
    // Interchanged vertical pass: outer loop over filter taps, inner sequential loop
    // across `row_bytes` into a reusable L1-resident i32 accumulator (Pillow itself uses
    // int32_t; max sum 255 * 1.125 * 2^22 + 2^21 ~= 1.21e9 < i32::MAX, so 2x wider SIMD
    // and bit-exact to Pillow).
    let half32 = half as i32;
    let mut acc = vec![0i32; row_bytes];
    for (yy, &(ymin, start, len)) in vt.bounds.iter().enumerate() {
        acc.fill(half32);
        let ks = &vt.weights[start..start + len];
        for (y, &wt) in ks.iter().enumerate() {
            let srow = &src.data[(ymin + y) * row_bytes..(ymin + y + 1) * row_bytes];
            for (a, &v) in acc.iter_mut().zip(srow) {
                *a += i32::from(v) * wt;
            }
        }
        let drow = &mut out.data[yy * row_bytes..(yy + 1) * row_bytes];
        for (d, &a) in drow.iter_mut().zip(&acc) {
            *d = clip8(i64::from(a));
        }
    }
    out
}

/// Dense `(out, in)` weights of torch's antialiased bilinear resize (`align_corners=False`):
/// the Pillow coefficients in f64, normalised, cast to f32, no integer step (spec §5.4).
pub fn aa_weights(in_size: usize, out_size: usize) -> Vec<f32> {
    let mut w = vec![0f32; in_size * out_size];
    for (o, (xmin, k)) in coeffs(in_size, out_size, Filter::Bilinear)
        .into_iter()
        .enumerate()
    {
        for (j, v) in k.into_iter().enumerate() {
            w[o * in_size + xmin + j] = v as f32;
        }
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_size_is_copy_and_uniform_stays_uniform() {
        let img = Rgb {
            width: 7,
            height: 5,
            data: vec![77; 7 * 5 * 3],
        };
        assert_eq!(resize(&img, 7, 5, Filter::Bicubic), img);
        for (w, h) in [(3, 2), (20, 11), (7, 9), (2, 5)] {
            for f in [Filter::Bilinear, Filter::Bicubic] {
                let r = resize(&img, w, h, f);
                assert_eq!((r.width, r.height), (w, h));
                assert!(r.data.iter().all(|&v| v == 77), "{w}x{h} {f:?}");
            }
        }
    }

    #[test]
    fn aa_weights_rows_sum_to_one() {
        for (i, o) in [(16, 5), (16, 16), (16, 40)] {
            let w = aa_weights(i, o);
            for r in 0..o {
                let s: f32 = w[r * i..(r + 1) * i].iter().sum();
                assert!((s - 1.0).abs() < 1e-5);
            }
        }
    }
}
