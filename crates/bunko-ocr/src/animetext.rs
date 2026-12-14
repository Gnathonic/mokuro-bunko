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

/// Separable area downscale of `bgr` (`sw > w && sh > h`) into `dst` (row stride
/// `dst_stride` pixels). When `SWAP_RB` is true, writes RGB order; otherwise keeps BGR.
fn area_shrink_into<const SWAP_RB: bool>(
    bgr: &BgrImage,
    w: usize,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    let (sw, sh) = (bgr.width(), bgr.height());
    let (fx, fy) = (sw as f64 / w as f64, sh as f64 / h as f64);
    let src = bgr.as_raw();
    let spans = |n: usize, f: f64, limit: usize| -> Vec<(usize, usize, f64, f64, f64)> {
        (0..n)
            .map(|i| {
                let (a, b) = (i as f64 * f, ((i + 1) as f64 * f).min(limit as f64));
                let (i0, i1) = (a.floor() as usize, (b.ceil() as usize).min(limit).max(1));
                let w0 = 1.0 - (a - i0 as f64);
                let w1 = 1.0 - (i1 as f64 - b);
                let wsum = if i1 <= i0 + 1 {
                    w0
                } else {
                    w0 + (i1 - i0 - 2) as f64 + w1
                };
                (i0, i1, w0, w1, wsum)
            })
            .collect()
    };
    let (xs, ys) = (spans(w, fx, sw), spans(h, fy, sh));
    let inv_wx: Vec<f64> = xs
        .iter()
        .map(|&(_, _, _, _, wx_sum)| 1.0 / wx_sum.max(f64::MIN_POSITIVE))
        .collect();

    // Horizontal pass over one source row, writing weighted channel sums into `hrow` (len `3 * w`).
    let hpass = |sy: usize, hrow: &mut [f64]| {
        let srow = src[sy * sw * 3..(sy + 1) * sw * 3].as_chunks::<3>().0;
        for (dst_sum, &(x0, x1, wx0, wx1, _)) in hrow.as_chunks_mut::<3>().0.iter_mut().zip(&xs) {
            let p0 = srow[x0];
            let mut s0 = f64::from(p0[0]) * wx0;
            let mut s1 = f64::from(p0[1]) * wx0;
            let mut s2 = f64::from(p0[2]) * wx0;
            if x1 > x0 + 2 {
                let (mut i0, mut i1, mut i2) = (0u32, 0u32, 0u32);
                for px in &srow[x0 + 1..x1 - 1] {
                    i0 += u32::from(px[0]);
                    i1 += u32::from(px[1]);
                    i2 += u32::from(px[2]);
                }
                s0 += f64::from(i0);
                s1 += f64::from(i1);
                s2 += f64::from(i2);
            }
            if x1 > x0 + 1 {
                let pe = srow[x1 - 1];
                s0 += f64::from(pe[0]) * wx1;
                s1 += f64::from(pe[1]) * wx1;
                s2 += f64::from(pe[2]) * wx1;
            }
            *dst_sum = [s0, s1, s2];
        }
    };

    // Adjacent output rows share at most one boundary source row (`y0 == prev y1 - 1`).
    let mut cached_sy = usize::MAX;
    let mut cached_h = vec![0.0f64; w * 3];
    let mut scratch_h = vec![0.0f64; w * 3];
    let mut vacc = vec![0.0f64; w * 3];

    for (y, &(y0, y1, wy0, wy1, wy_sum)) in ys.iter().enumerate() {
        vacc.fill(0.0);
        for sy in y0..y1 {
            let wy = if sy == y0 {
                wy0
            } else if sy + 1 == y1 {
                wy1
            } else {
                1.0
            };
            let hrow: &[f64] = if sy == cached_sy {
                &cached_h
            } else if sy + 1 == y1 {
                hpass(sy, &mut cached_h);
                cached_sy = sy;
                &cached_h
            } else {
                hpass(sy, &mut scratch_h);
                &scratch_h
            };
            for (a, &h) in vacc.iter_mut().zip(hrow) {
                *a += h * wy;
            }
        }
        let inv_wy = 1.0 / wy_sum.max(f64::MIN_POSITIVE);
        let drow = &mut dst[y * dst_stride * 3..y * dst_stride * 3 + w * 3];
        for ((dpx, acc), &iwx) in drow
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(vacc.as_chunks::<3>().0)
            .zip(&inv_wx)
        {
            let inv = iwx * inv_wy;
            let c0 = (acc[0] * inv).round() as u8;
            let c1 = (acc[1] * inv).round() as u8;
            let c2 = (acc[2] * inv).round() as u8;
            if SWAP_RB {
                *dpx = [c2, c1, c0];
            } else {
                *dpx = [c0, c1, c2];
            }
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
