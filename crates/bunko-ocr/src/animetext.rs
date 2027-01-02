//! AnimeText YOLO12 (deepghs; GPL-3.0 weights) as a block detector.
//!
//! Written against the model's tensors: `images` is float32 `[1, 3, H, W]` (the page
//! scaled so its longer side is 640, on a grey canvas whose sides are multiples of 32,
//! red channel first, values 0..1) and `output0` is float32 `[1, 5, N]`: per candidate
//! the box's centre, width and height in input pixels, and its score. There is one
//! class: text.

use std::path::Path;
use std::sync::Arc;

use crate::blocks::{BlockDetector, TextBlock, drop_containers, drop_parts, suppress};
use crate::error::{Error, Result};
use crate::image::{BgrImage, resize_linear};
use crate::lines::{DetectorInfo, DetectorPass};
use crate::py;
use crate::runtime::{Model, RuntimeOptions, TensorBuf};

/// The longer side of the network's input.
pub const SIDE: usize = 640;
const STRIDE: usize = 32;
/// The canvas colour around the page (the value the network was trained with).
pub const PAD_BYTE: u8 = 114;
/// A candidate is a block from this score up.
pub const MIN_SCORE: f32 = 0.3;
/// Of two candidates overlapping by more than this, the better one stays.
pub const OVERLAP: f32 = 0.5;
/// A box holding two or more others (80% of each) is a box around several blocks.
const CONTAINER_PARTS: usize = 2;
const CONTAINER_INSIDE: f32 = 0.8;
/// Blocks thinner than this many page pixels are dropped.
const MIN_SIDE: f32 = 4.0;

/// The loaded detector.
#[derive(Debug)]
pub struct AnimeText {
    model: Arc<Model>,
}

impl AnimeText {
    pub fn load(path: &Path, opts: &RuntimeOptions) -> Result<Self> {
        Ok(Self {
            model: Arc::new(Model::load(path, opts)?),
        })
    }
}

/// Area downscale of `bgr` (`sw > w && sh > h`) into `dst` (row stride `dst_stride`
/// pixels). When `SWAP_RB` is true, writes RGB order; otherwise keeps BGR.
///
/// The arithmetic is the reference's, term for term: each output pixel sums
/// `(pixel * wx) * wy` in row-major order and divides by the summed weight (no
/// reassociation and no reciprocal multiplication, so exact `.5` ties round identically).
/// Spans whose weights are all `1.0` accumulate in checked `u64` while `255 * area <= 2^53`
/// (every partial f64 sum is an exact integer); fractional spans peel the boundary rows
/// and columns to skip multiplying by `1.0` and process four neighbouring output columns
/// together in `[b, g, r, weight]` f64x4 accumulators so the add latency overlaps and
/// vectorises cleanly without altering operation order.
fn area_shrink_into<const SWAP_RB: bool>(
    bgr: &BgrImage,
    w: usize,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support verified above.
        unsafe {
            area_shrink_into_avx2::<SWAP_RB>(bgr, w, h, dst, dst_stride);
        }
        return;
    }
    area_shrink_into_inner::<SWAP_RB>(bgr, w, h, dst, dst_stride);
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn area_shrink_into_avx2<const SWAP_RB: bool>(
    bgr: &BgrImage,
    w: usize,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    area_shrink_into_inner::<SWAP_RB>(bgr, w, h, dst, dst_stride);
}

#[inline(always)]
fn add_row_weighted(
    srow: &[u8],
    x0: usize,
    x1: usize,
    wx0: f64,
    wx1: f64,
    wy: f64,
    acc: &mut [f64; 4],
) {
    if x0 >= x1 {
        return;
    }
    let p0 = &srow[x0 * 3..x0 * 3 + 3];
    let v0 = [f64::from(p0[0]), f64::from(p0[1]), f64::from(p0[2]), 1.0];
    for k in 0..4 {
        acc[k] += (v0[k] * wx0) * wy;
    }
    if x0 + 1 < x1 {
        let mid = &srow[(x0 + 1) * 3..(x1 - 1) * 3];
        for px in mid.as_chunks::<3>().0 {
            let v = [f64::from(px[0]), f64::from(px[1]), f64::from(px[2]), 1.0];
            for k in 0..4 {
                acc[k] += v[k] * wy;
            }
        }
        let p1 = &srow[(x1 - 1) * 3..(x1 - 1) * 3 + 3];
        let v1 = [f64::from(p1[0]), f64::from(p1[1]), f64::from(p1[2]), 1.0];
        for k in 0..4 {
            acc[k] += (v1[k] * wx1) * wy;
        }
    }
}

#[inline(always)]
fn add_row_unit(srow: &[u8], x0: usize, x1: usize, wx0: f64, wx1: f64, acc: &mut [f64; 4]) {
    if x0 >= x1 {
        return;
    }
    let p0 = &srow[x0 * 3..x0 * 3 + 3];
    let v0 = [f64::from(p0[0]), f64::from(p0[1]), f64::from(p0[2]), 1.0];
    for k in 0..4 {
        acc[k] += v0[k] * wx0;
    }
    if x0 + 1 < x1 {
        let mid = &srow[(x0 + 1) * 3..(x1 - 1) * 3];
        for px in mid.as_chunks::<3>().0 {
            let v = [f64::from(px[0]), f64::from(px[1]), f64::from(px[2]), 1.0];
            for k in 0..4 {
                acc[k] += v[k];
            }
        }
        let p1 = &srow[(x1 - 1) * 3..(x1 - 1) * 3 + 3];
        let v1 = [f64::from(p1[0]), f64::from(p1[1]), f64::from(p1[2]), 1.0];
        for k in 0..4 {
            acc[k] += v1[k] * wx1;
        }
    }
}

#[inline(always)]
fn area_shrink_into_inner<const SWAP_RB: bool>(
    bgr: &BgrImage,
    w: usize,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    let (sw, sh) = (bgr.width(), bgr.height());
    let (fx, fy) = (sw as f64 / w as f64, sh as f64 / h as f64);
    let src = bgr.as_raw();
    // Per axis: the source span of each destination pixel, with the share of its
    // first and last source pixels.
    let spans = |n: usize, f: f64, limit: usize| -> Vec<(usize, usize, f64, f64)> {
        (0..n)
            .map(|i| {
                let (a, b) = (i as f64 * f, ((i + 1) as f64 * f).min(limit as f64));
                let (i0, i1) = (a.floor() as usize, (b.ceil() as usize).min(limit).max(1));
                (i0, i1, 1.0 - (a - i0 as f64), 1.0 - (i1 as f64 - b))
            })
            .collect()
    };
    let (xs, ys) = (spans(w, fx, sw), spans(h, fy, sh));
    let all_unit_x = xs.iter().all(|&(_, _, w0, w1)| w0 == 1.0 && w1 == 1.0);
    let all_unit_y = ys.iter().all(|&(_, _, w0, w1)| w0 == 1.0 && w1 == 1.0);
    const MAX_EXACT_INT: u64 = 1u64 << 53;

    if all_unit_x && all_unit_y {
        for (y, &(y0, y1, _, _)) in ys.iter().enumerate() {
            let drow = &mut dst[y * dst_stride * 3..y * dst_stride * 3 + w * 3];
            let row_h = y1.saturating_sub(y0);
            for (dpx, &(x0, x1, _, _)) in drow.as_chunks_mut::<3>().0.iter_mut().zip(&xs) {
                let col_w = x1.saturating_sub(x0);
                if let Some(area) = row_h.checked_mul(col_w)
                    && area > 0
                    && (area as u64)
                        .checked_mul(255)
                        .is_some_and(|m| m <= MAX_EXACT_INT)
                {
                    let mut sum = [0u64; 3];
                    for sy in y0..y1 {
                        let slice = &src[(sy * sw + x0) * 3..(sy * sw + x1) * 3];
                        for px in slice.as_chunks::<3>().0 {
                            sum[0] += u64::from(px[0]);
                            sum[1] += u64::from(px[1]);
                            sum[2] += u64::from(px[2]);
                        }
                    }
                    let weight = area as f64;
                    let c = [
                        (sum[0] as f64 / weight).round() as u8,
                        (sum[1] as f64 / weight).round() as u8,
                        (sum[2] as f64 / weight).round() as u8,
                    ];
                    *dpx = if SWAP_RB { [c[2], c[1], c[0]] } else { c };
                    continue;
                }
                let mut acc = [0.0f64; 4];
                for sy in y0..y1 {
                    let slice = &src[(sy * sw + x0) * 3..(sy * sw + x1) * 3];
                    for px in slice.as_chunks::<3>().0 {
                        acc[0] += f64::from(px[0]);
                        acc[1] += f64::from(px[1]);
                        acc[2] += f64::from(px[2]);
                        acc[3] += 1.0;
                    }
                }
                let weight = acc[3].max(f64::MIN_POSITIVE);
                let c = [
                    (acc[0] / weight).round() as u8,
                    (acc[1] / weight).round() as u8,
                    (acc[2] / weight).round() as u8,
                ];
                *dpx = if SWAP_RB { [c[2], c[1], c[0]] } else { c };
            }
        }
        return;
    }

    for (y, &(y0, y1, wy0, wy1)) in ys.iter().enumerate() {
        let drow = &mut dst[y * dst_stride * 3..y * dst_stride * 3 + w * 3];
        if y0 >= y1 {
            drow.fill(0);
            continue;
        }
        let dpxs = drow.as_chunks_mut::<3>().0;
        let first_row = &src[y0 * sw * 3..(y0 + 1) * sw * 3];
        let last_row = &src[(y1 - 1) * sw * 3..y1 * sw * 3];
        let mut x = 0;
        while x + 4 <= w {
            let mut acc = [[0.0f64; 4]; 4];
            let sp = [xs[x], xs[x + 1], xs[x + 2], xs[x + 3]];
            if wy0 == 1.0 {
                for i in 0..4 {
                    add_row_unit(first_row, sp[i].0, sp[i].1, sp[i].2, sp[i].3, &mut acc[i]);
                }
            } else {
                for i in 0..4 {
                    add_row_weighted(
                        first_row,
                        sp[i].0,
                        sp[i].1,
                        sp[i].2,
                        sp[i].3,
                        wy0,
                        &mut acc[i],
                    );
                }
            }
            for sy in (y0 + 1)..(y1 - 1) {
                let srow = &src[sy * sw * 3..(sy + 1) * sw * 3];
                for i in 0..4 {
                    add_row_unit(srow, sp[i].0, sp[i].1, sp[i].2, sp[i].3, &mut acc[i]);
                }
            }
            if y0 + 1 < y1 {
                if wy1 == 1.0 {
                    for i in 0..4 {
                        add_row_unit(last_row, sp[i].0, sp[i].1, sp[i].2, sp[i].3, &mut acc[i]);
                    }
                } else {
                    for i in 0..4 {
                        add_row_weighted(
                            last_row,
                            sp[i].0,
                            sp[i].1,
                            sp[i].2,
                            sp[i].3,
                            wy1,
                            &mut acc[i],
                        );
                    }
                }
            }
            for i in 0..4 {
                let weight = acc[i][3].max(f64::MIN_POSITIVE);
                let c = [
                    (acc[i][0] / weight).round() as u8,
                    (acc[i][1] / weight).round() as u8,
                    (acc[i][2] / weight).round() as u8,
                ];
                dpxs[x + i] = if SWAP_RB { [c[2], c[1], c[0]] } else { c };
            }
            x += 4;
        }
        while x < w {
            let (x0, x1, wx0, wx1) = xs[x];
            let mut acc = [0.0f64; 4];
            if wy0 == 1.0 {
                add_row_unit(first_row, x0, x1, wx0, wx1, &mut acc);
            } else {
                add_row_weighted(first_row, x0, x1, wx0, wx1, wy0, &mut acc);
            }
            for sy in (y0 + 1)..(y1 - 1) {
                let srow = &src[sy * sw * 3..(sy + 1) * sw * 3];
                add_row_unit(srow, x0, x1, wx0, wx1, &mut acc);
            }
            if y0 + 1 < y1 {
                if wy1 == 1.0 {
                    add_row_unit(last_row, x0, x1, wx0, wx1, &mut acc);
                } else {
                    add_row_weighted(last_row, x0, x1, wx0, wx1, wy1, &mut acc);
                }
            }
            let weight = acc[3].max(f64::MIN_POSITIVE);
            let c = [
                (acc[0] / weight).round() as u8,
                (acc[1] / weight).round() as u8,
                (acc[2] / weight).round() as u8,
            ];
            dpxs[x] = if SWAP_RB { [c[2], c[1], c[0]] } else { c };
            x += 1;
        }
    }
}

/// The page shrunk to `(w, h)` by averaging the pixels each new pixel covers (what a
/// detector wants of a page four times its input), or stretched bilinearly when the
/// page is the smaller one.
#[cfg_attr(not(test), allow(dead_code))]
fn fit(bgr: &BgrImage, w: usize, h: usize) -> BgrImage {
    let (sw, sh) = (bgr.width(), bgr.height());
    if w >= sw || h >= sh {
        return resize_linear(bgr.view(), w, h);
    }
    let mut out = vec![0u8; w * h * 3];
    area_shrink_into::<false>(bgr, w, h, &mut out, w);
    BgrImage::from_raw(w, h, out).unwrap_or_else(|| BgrImage::zeros(w, h))
}

/// What the page becomes for the network: `(scale, scaled width, scaled height, canvas
/// width, canvas height)`.
pub fn input_size(width: usize, height: usize) -> (f64, usize, usize, usize, usize) {
    let scale = SIDE as f64 / width.max(height).max(1) as f64;
    let fit = |v: usize| (py::round_int(v as f64 * scale).max(1) as usize).min(SIDE);
    let (w, h) = (fit(width), fit(height));
    (
        scale,
        w,
        h,
        w.div_ceil(STRIDE) * STRIDE,
        h.div_ceil(STRIDE) * STRIDE,
    )
}

/// A page letterboxed for the network, as both routes feed it: the page scaled by
/// `scale` (its longer side 640) at the top left of a canvas of [`PAD_BYTE`] whose sides
/// are multiples of 32, in RGB.
#[derive(Debug, Clone, PartialEq)]
pub struct Canvas {
    pub rgb: bunko_vlm::Rgb,
    /// Page pixels to canvas pixels.
    pub scale: f64,
    /// The page's `(width, height)`.
    pub page: (usize, usize),
}

/// The page on its canvas ([`input_size`], [`fit`], BGR to RGB); `None` for a page of
/// zero width or height, which has no blocks.
pub fn canvas(bgr: &BgrImage) -> Option<Canvas> {
    let (pw, ph) = (bgr.width(), bgr.height());
    if pw == 0 || ph == 0 {
        return None;
    }
    let (scale, w, h, cw, ch) = input_size(pw, ph);
    let mut data = vec![PAD_BYTE; cw * ch * 3];
    if w < pw && h < ph {
        area_shrink_into::<true>(bgr, w, h, &mut data, cw);
    } else {
        crate::image::resize_linear_rows(bgr.view(), w, h, |row, line| {
            let dst = &mut data[row * cw * 3..][..w * 3];
            for (d, s) in dst
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(line.as_chunks::<3>().0)
            {
                *d = [s[2], s[1], s[0]];
            }
        });
    }
    Some(Canvas {
        rgb: bunko_vlm::Rgb::from_raw(cw, ch, data)?,
        scale,
        page: (pw, ph),
    })
}

/// The candidates of a `[5, n]` output (row-major) that [`blocks_from_output`] can
/// keep, in index order, as a `[5, k]` output and `k`: those scored `min_score` or more
/// (and a NaN score, which `blocks_from_output` does not skip either). With `min_score`
/// at most [`MIN_SCORE`], `blocks_from_output` gives the same blocks from either.
pub fn compact_candidates(out: &[f32], n: usize, min_score: f32) -> (Vec<f32>, usize) {
    let kept: Vec<usize> = (0..n)
        .filter(|&i| {
            let score = out[4 * n + i];
            score >= min_score || score.is_nan()
        })
        .collect();
    let k = kept.len();
    let mut small = vec![0.0f32; 5 * k];
    for (j, &i) in kept.iter().enumerate() {
        for row in 0..5 {
            small[row * k + j] = out[row * n + i];
        }
    }
    (small, k)
}

/// The network's candidates (`[5, n]` row-major: centre x, centre y, width, height,
/// score, in input pixels) as the page's blocks: scored, in page pixels, the better of
/// two overlapping ones, no box around several blocks and no box of a block's part.
pub fn blocks_from_output(
    out: &[f32],
    n: usize,
    scale: f64,
    page: (usize, usize),
) -> Vec<TextBlock> {
    let (pw, ph) = (page.0 as f32, page.1 as f32);
    let s = scale as f32;
    let mut found = Vec::new();
    for i in 0..n {
        let score = out[4 * n + i];
        if score < MIN_SCORE {
            continue;
        }
        let (cx, cy, w, h) = (out[i], out[n + i], out[2 * n + i], out[3 * n + i]);
        let bbox = [
            ((cx - w / 2.0) / s).clamp(0.0, pw),
            ((cy - h / 2.0) / s).clamp(0.0, ph),
            ((cx + w / 2.0) / s).clamp(0.0, pw),
            ((cy + h / 2.0) / s).clamp(0.0, ph),
        ];
        if bbox[2] - bbox[0] >= MIN_SIDE && bbox[3] - bbox[1] >= MIN_SIDE {
            found.push(TextBlock { bbox, score });
        }
    }
    drop_parts(
        drop_containers(suppress(found, OVERLAP), CONTAINER_PARTS, CONTAINER_INSIDE),
        CONTAINER_INSIDE,
    )
}

impl BlockDetector for AnimeText {
    fn detect(&self, bgr: &BgrImage) -> Result<(Vec<TextBlock>, DetectorInfo)> {
        let mut info = DetectorInfo {
            side: SIDE as u32,
            tile: "off".into(),
            ..Default::default()
        };
        let Some(c) = canvas(bgr) else {
            return Ok((Vec::new(), info));
        };
        let (cw, ch) = (c.rgb.width, c.rgb.height);
        let x = bunko_vlm::animetext::canvas_chw(&c.rgb);
        let blocks = self.model.run_named_with(
            vec![("images", TensorBuf::f32(&[1, 3, ch, cw], x))],
            &["output0"],
            |out| {
                let (n, data) = out
                    .first()
                    .and_then(|t| match t.shape.as_slice() {
                        [1, 5, n] => t.as_f32().map(|d| (*n, d)),
                        _ => None,
                    })
                    .ok_or_else(|| {
                        Error::ModelOutput(format!(
                            "AnimeText output has shape {:?}",
                            out.first().map(|t| t.shape.clone())
                        ))
                    })?;
                Ok(blocks_from_output(data, n, c.scale, c.page))
            },
        )?;
        info.passes.push(DetectorPass {
            scale: py::round_to(c.scale, 4),
            tiles: 1,
            lines: blocks.len(),
            why: "animetext".into(),
        });
        Ok((blocks, info))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `fit` as it was before the separable rewrite (a8150c0f..0c94d930), kept verbatim
    /// as the reference: the area shrink must give these bytes exactly.
    fn reference_fit(bgr: &BgrImage, w: usize, h: usize) -> BgrImage {
        let (sw, sh) = (bgr.width(), bgr.height());
        if w >= sw || h >= sh {
            return resize_linear(bgr.view(), w, h);
        }
        let (fx, fy) = (sw as f64 / w as f64, sh as f64 / h as f64);
        let src = bgr.as_raw();
        let mut out = vec![0u8; w * h * 3];
        // Per axis: the source span of each destination pixel, with the share of its
        // first and last source pixels.
        let spans = |n: usize, f: f64, limit: usize| -> Vec<(usize, usize, f64, f64)> {
            (0..n)
                .map(|i| {
                    let (a, b) = (i as f64 * f, ((i + 1) as f64 * f).min(limit as f64));
                    let (i0, i1) = (a.floor() as usize, (b.ceil() as usize).min(limit).max(1));
                    (i0, i1, 1.0 - (a - i0 as f64), 1.0 - (i1 as f64 - b))
                })
                .collect()
        };
        let (xs, ys) = (spans(w, fx, sw), spans(h, fy, sh));
        for (y, &(y0, y1, wy0, wy1)) in ys.iter().enumerate() {
            for (x, &(x0, x1, wx0, wx1)) in xs.iter().enumerate() {
                let (mut sum, mut weight) = ([0.0f64; 3], 0.0f64);
                for sy in y0..y1 {
                    let wy = if sy == y0 {
                        wy0
                    } else if sy + 1 == y1 {
                        wy1
                    } else {
                        1.0
                    };
                    for sx in x0..x1 {
                        let wx = if sx == x0 {
                            wx0
                        } else if sx + 1 == x1 {
                            wx1
                        } else {
                            1.0
                        };
                        let px = &src[(sy * sw + sx) * 3..][..3];
                        for c in 0..3 {
                            sum[c] += f64::from(px[c]) * wx * wy;
                        }
                        weight += wx * wy;
                    }
                }
                for c in 0..3 {
                    out[(y * w + x) * 3 + c] =
                        (sum[c] / weight.max(f64::MIN_POSITIVE)).round() as u8;
                }
            }
        }
        BgrImage::from_raw(w, h, out).unwrap_or_else(|| BgrImage::zeros(w, h))
    }

    #[test]
    fn the_area_shrink_is_the_reference_byte_for_byte() {
        // Means of exactly .5 round up. A 6x15 block of 1s and 2s (sum 135 over 90
        // pixels: 1.5) is one where `sum * (1/6 * 1/15)` comes out under 1.5 and
        // rounded to 1; likewise 7x14 summing to 147.
        for (bw, bh, ones) in [(6usize, 15usize, 45usize), (7, 14, 49)] {
            let mut block = vec![0u8; bw * bh * 3];
            for (i, px) in block.chunks_mut(3).enumerate() {
                px.fill(if i < ones { 1 } else { 2 });
            }
            let block = BgrImage::from_raw(bw, bh, block).unwrap();
            assert_eq!(
                reference_fit(&block, 1, 1).as_raw(),
                &[2, 2, 2],
                "{bw}x{bh}"
            );
            assert_eq!(fit(&block, 1, 1).as_raw(), &[2, 2, 2], "{bw}x{bh}");
        }
        // Noise at integer and fractional factors.
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        for (sw, sh, w, h) in [
            (12, 12, 2, 2),
            (1000, 700, 640, 448),
            (1654, 2339, 453, 640),
            (777, 333, 640, 274),
            (31, 17, 7, 5),
        ] {
            let data: Vec<u8> = (0..sw * sh * 3)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    (seed >> 56) as u8
                })
                .collect();
            let page = BgrImage::from_raw(sw, sh, data).unwrap();
            assert_eq!(
                fit(&page, w, h).as_raw(),
                reference_fit(&page, w, h).as_raw(),
                "{sw}x{sh} -> {w}x{h}"
            );
        }
    }

    #[test]
    fn area_shrink_matches_reference_for_both_swaps_and_strided_padding() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_u8 = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 56) as u8
        };
        for (sw, sh, w, h, pad_cols) in [
            (5, 5, 1, 1, 3),
            (11, 7, 3, 2, 4),
            (12, 12, 2, 2, 5),
            (16, 12, 4, 3, 2),
            (31, 17, 7, 5, 3),
            (100, 70, 64, 45, 7),
            (1654, 2339, 453, 640, 27),
        ] {
            // Asymmetric per-channel values so channel-swap errors cannot cancel.
            let mut data = Vec::with_capacity(sw * sh * 3);
            for i in 0..sw * sh {
                let b = next_u8();
                let g = next_u8().wrapping_add((i % 29) as u8);
                let r = next_u8().wrapping_add((i % 97) as u8);
                data.extend_from_slice(&[b, g, r]);
            }
            let page = BgrImage::from_raw(sw, sh, data).unwrap();
            let reference = reference_fit(&page, w, h);
            let ref_raw = reference.as_raw();
            let stride = w + pad_cols;
            const SENTINEL: u8 = 0xA5;

            for (label, portable) in [("dispatched", false), ("portable", true)] {
                for swap_rb in [false, true] {
                    let mut buf = vec![SENTINEL; (h + 2) * stride * 3];
                    match (portable, swap_rb) {
                        (false, true) => area_shrink_into::<true>(&page, w, h, &mut buf, stride),
                        (false, false) => area_shrink_into::<false>(&page, w, h, &mut buf, stride),
                        (true, true) => {
                            area_shrink_into_inner::<true>(&page, w, h, &mut buf, stride)
                        }
                        (true, false) => {
                            area_shrink_into_inner::<false>(&page, w, h, &mut buf, stride)
                        }
                    }
                    for y in 0..h {
                        let dst_row = &buf[y * stride * 3..(y + 1) * stride * 3];
                        let ref_row = &ref_raw[y * w * 3..(y + 1) * w * 3];
                        for x in 0..w {
                            let d = &dst_row[x * 3..x * 3 + 3];
                            let r = &ref_row[x * 3..x * 3 + 3];
                            let want = if swap_rb {
                                [r[2], r[1], r[0]]
                            } else {
                                [r[0], r[1], r[2]]
                            };
                            assert_eq!(
                                d, want,
                                "{label} {sw}x{sh}->{w}x{h} swap={swap_rb} at ({x},{y})"
                            );
                        }
                        assert!(
                            dst_row[w * 3..].iter().all(|&v| v == SENTINEL),
                            "{label} row padding clobbered at y={y}"
                        );
                    }
                    assert!(
                        buf[h * stride * 3..].iter().all(|&v| v == SENTINEL),
                        "{label} trailing sentinel rows clobbered"
                    );
                }
            }
        }
    }

    #[test]
    fn the_page_fits_640_on_a_canvas_of_32s() {
        assert_eq!(input_size(1709, 2800), (640.0 / 2800.0, 391, 640, 416, 640));
        assert_eq!(input_size(640, 320), (1.0, 640, 320, 640, 320));
        // A small page is scaled up.
        let (scale, w, h, cw, ch) = input_size(100, 50);
        assert_eq!((scale, w, h, cw, ch), (6.4, 640, 320, 640, 320));
    }

    #[test]
    fn candidates_become_blocks_in_page_pixels() {
        // Three candidates at half scale: a block, a weaker copy of it, and noise.
        let n = 3;
        let mut out = vec![0.0f32; 5 * n];
        for (i, c) in [
            [100.0, 200.0, 40.0, 100.0, 0.9],
            [102.0, 200.0, 40.0, 100.0, 0.5],
            [300.0, 300.0, 50.0, 50.0, 0.1],
        ]
        .iter()
        .enumerate()
        {
            for k in 0..5 {
                out[k * n + i] = c[k];
            }
        }
        let blocks = blocks_from_output(&out, n, 0.5, (1000, 1000));
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].bbox, [160.0, 300.0, 240.0, 500.0]);
        assert_eq!(blocks[0].score, 0.9);
    }

    #[test]
    fn shrinking_averages_what_each_pixel_covers() {
        // 4 x 2 → 2 x 1: each new pixel is the mean of a 2 x 2 square.
        let mut data = Vec::new();
        for v in [0u8, 100, 200, 40, 20, 80, 0, 160] {
            data.extend_from_slice(&[v, v, v]);
        }
        let page = BgrImage::from_raw(4, 2, data).unwrap();
        let small = fit(&page, 2, 1);
        assert_eq!(small.as_raw(), &[50, 50, 50, 100, 100, 100]);
    }

    /// The canvas colour as the old tensor wrote it.
    const PAD: f32 = 114.0 / 255.0;

    /// The input tensor as `detect` built it before the canvas was shared with the GPU
    /// route, kept here as the reference.
    fn old_input(bgr: &BgrImage) -> Vec<f32> {
        let (_, w, h, cw, ch) = input_size(bgr.width(), bgr.height());
        let small = fit(bgr, w, h);
        let plane = cw * ch;
        let mut x = vec![PAD; 3 * plane];
        for (row, line) in small.as_raw().chunks_exact(w * 3).enumerate() {
            for (col, px) in line.as_chunks::<3>().0.iter().enumerate() {
                let at = row * cw + col;
                // Blue, green, red in the page; red first in the tensor.
                x[at] = f32::from(px[2]) / 255.0;
                x[plane + at] = f32::from(px[1]) / 255.0;
                x[2 * plane + at] = f32::from(px[0]) / 255.0;
            }
        }
        x
    }

    fn gradient(w: usize, h: usize) -> BgrImage {
        let data = (0..w * h * 3).map(|i| (i * 7 % 251) as u8).collect();
        BgrImage::from_raw(w, h, data).unwrap()
    }

    #[test]
    fn canvas_and_chw_equal_the_old_tensor() {
        for (w, h) in [(3, 2), (1000, 700), (640, 640), (2000, 100)] {
            let page = gradient(w, h);
            let c = canvas(&page).unwrap();
            let new: Vec<u32> = bunko_vlm::animetext::canvas_chw(&c.rgb)
                .iter()
                .map(|v| v.to_bits())
                .collect();
            let old: Vec<u32> = old_input(&page).iter().map(|v| v.to_bits()).collect();
            assert_eq!(new, old, "{w}x{h}");
            assert!(bunko_vlm::animetext::canvas_ok(c.rgb.width, c.rgb.height));
            assert_eq!(c.page, (w, h));
            assert_eq!(c.scale, input_size(w, h).0);
        }
        assert!(canvas(&BgrImage::zeros(0, 5)).is_none());
        assert!(canvas(&BgrImage::zeros(5, 0)).is_none());
    }

    #[test]
    fn compact_candidates_give_the_same_blocks() {
        // n = 6: cx, cy, w, h, score rows
        let n = 6;
        let mut out = vec![0.0f32; 5 * n];
        let rows = [
            [100., 100., 50., 80., 0.9],
            [10., 10., 5., 5., 0.1],
            [300., 200., 60., 60., 0.35],
            [400., 400., 40., 40., 0.3],
            [500., 50., 30., 30., 0.29],
            [110., 105., 50., 80., 0.8],
        ];
        for (i, r) in rows.iter().enumerate() {
            for c in 0..5 {
                out[c * n + i] = r[c];
            }
        }
        let (small, k) = compact_candidates(&out, n, MIN_SCORE);
        assert_eq!(k, 4);
        assert_eq!(small.len(), 5 * k);
        assert_eq!(small[4 * k + 2], 0.3);
        assert_eq!(
            blocks_from_output(&small, k, 0.5, (1280, 960)),
            blocks_from_output(&out, n, 0.5, (1280, 960))
        );
        assert_eq!(compact_candidates(&[], 0, MIN_SCORE), (Vec::new(), 0));
    }
}
