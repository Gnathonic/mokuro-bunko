//! The preprocessing of the text-box recognizers, **manga-ocr-charspot-small** and
//! **manga-ocr-nar-small** (muscgab), shared by the ONNX Runtime route
//! (`bunko-engines`, CPU) and the libtorch route (`bunko-torch`, GPU), so both build
//! bit-identical tensors. It follows the pre- and post-processing of the Apache-2.0
//! inference code the models are published with.
//!
//! The crop is scaled to fit a grid (aspect kept, Pillow's bicubic), put in the grid's
//! top-left corner and the rest filled with the median colour of the scaled crop's
//! border.

use std::ops::Range;
use std::path::Path;

use crate::resample::{Filter, resize};
use crate::{Rgb, VlmError};

/// charspot: the side of a grid cell in pixels, and how many cells a crop may take.
pub const CHARSPOT_CELL: usize = 16;
pub const CHARSPOT_BUDGET: usize = 256;
/// charspot's classes: the vocabulary padded to this many, then the `!?` glyphs.
pub const CHARSPOT_CLASSES: usize = 6818;
/// nar-small: the side of a patch, how many patches a crop may take, and the output
/// positions (the last may be the end mark).
pub const NAR_PATCH: usize = 14;
pub const NAR_BUDGET: usize = 324;
pub const NAR_SLOTS: usize = 161;
/// The normalisation, digit for digit as the model's package writes it.
pub const NAR_MEAN: [f32; 3] = [0.481_454_66, 0.457_827_5, 0.408_210_73];
#[allow(clippy::excessive_precision)]
pub const NAR_STD: [f32; 3] = [0.268_629_54, 0.261_302_58, 0.275_777_11];

fn asset(what: &str, path: &Path, e: impl std::fmt::Display) -> VlmError {
    VlmError::Asset(format!("{what} {}: {e}", path.display()))
}

/// The `characters` list of a vocabulary file.
pub fn load_characters(path: &Path) -> Result<Vec<String>, VlmError> {
    let text =
        std::fs::read_to_string(path).map_err(|e| VlmError::Io(path.display().to_string(), e))?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| asset("vocabulary", path, e))?;
    let chars: Option<Vec<String>> = value["characters"].as_array().map(|a| {
        a.iter()
            .map(|c| c.as_str().unwrap_or_default().to_string())
            .collect()
    });
    chars
        .filter(|c| !c.is_empty())
        .ok_or_else(|| asset("vocabulary", path, "no characters"))
}

/// The largest scale at which a `height` x `width` crop, cut into 14 px cells, takes
/// no more than `budget` cells: `(scale, rows, columns)`. Both models size their input
/// with this search (charspot then draws 16 px cells).
pub fn fit_grid(height: usize, width: usize, budget: usize) -> (f64, usize, usize) {
    let cells = |v: usize, s: f64| (v as f64 * s / 14.0).ceil() as usize;
    let (mut lo, mut hi) = (1e-4f64, 1000.0f64);
    for _ in 0..60 {
        let mid = (lo + hi) / 2.0;
        if cells(height, mid) * cells(width, mid) <= budget {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    (lo, cells(height, lo), cells(width, lo))
}

#[inline]
fn median_from_hist(hist: &[u32; 256], mid: usize) -> u8 {
    // Even count `2 * mid`: average of elements at 0-based indices `mid - 1` and `mid`.
    let mut acc = 0usize;
    let mut lo = 0u16;
    let mut found_lo = false;
    for (val, &cnt) in hist.iter().enumerate() {
        if cnt == 0 {
            continue;
        }
        acc += cnt as usize;
        if !found_lo && acc >= mid {
            lo = val as u16;
            found_lo = true;
        }
        if acc > mid {
            return ((lo + val as u16) / 2) as u8;
        }
    }
    lo as u8
}

/// Compute the median RGB border color of `small` (top/bottom rows + left/right columns,
/// corners twice) using 3 stack histograms (zero heap allocations).
fn border_median(small: &Rgb) -> [u8; 3] {
    let (rw, rh) = (small.width, small.height);
    let mut hists = [[0u32; 256]; 3];
    for y in [0, rh - 1] {
        let row = small.data[y * rw * 3..(y + 1) * rw * 3].as_chunks::<3>().0;
        for px in row {
            hists[0][px[0] as usize] += 1;
            hists[1][px[1] as usize] += 1;
            hists[2][px[2] as usize] += 1;
        }
    }
    for y in 0..rh {
        let left = y * rw * 3;
        let right = (y * rw + (rw - 1)) * 3;
        hists[0][small.data[left] as usize] += 1;
        hists[1][small.data[left + 1] as usize] += 1;
        hists[2][small.data[left + 2] as usize] += 1;
        hists[0][small.data[right] as usize] += 1;
        hists[1][small.data[right + 1] as usize] += 1;
        hists[2][small.data[right + 2] as usize] += 1;
    }
    let mid = rw + rh;
    [
        median_from_hist(&hists[0], mid),
        median_from_hist(&hists[1], mid),
        median_from_hist(&hists[2], mid),
    ]
}

/// Scale `crop` to `scaled` and put it in the top-left corner of a `canvas` sized
/// image filled with the median colour of the scaled crop's border.
pub fn on_canvas(crop: &Rgb, scaled: (usize, usize), canvas: (usize, usize)) -> Rgb {
    let (rw, rh) = scaled;
    let small = resize(crop, rw, rh, Filter::Bicubic);
    let fill = border_median(&small);
    let (cw, ch) = canvas;
    let mut data = vec![0u8; cw * ch * 3];
    for y in 0..rh {
        let src_row = &small.data[y * rw * 3..(y + 1) * rw * 3];
        let dst_row = &mut data[y * cw * 3..(y + 1) * cw * 3];
        dst_row[..rw * 3].copy_from_slice(src_row);
        if cw > rw {
            for px in dst_row[rw * 3..].as_chunks_mut::<3>().0 {
                *px = fill;
            }
        }
    }
    if ch > rh {
        for px in data[rh * cw * 3..].as_chunks_mut::<3>().0 {
            *px = fill;
        }
    }
    Rgb {
        width: cw,
        height: ch,
        data,
    }
}

fn round(x: f64) -> usize {
    x.round_ties_even().max(0.0) as usize
}

/// Whether a crop has no pixels (a block box of zero width or height): it reads `""`
/// without a model call.
pub fn empty(crop: &Rgb) -> bool {
    crop.width == 0 || crop.height == 0
}

// --- charspot ----------------------------------------------------------------
//
// Attribution (Apache License 2.0, section 4). The charspot code in this section
// (`charspot_canvas`, the decode `charspot_detect` / `charspot_nms`, the reading-order
// `charspot_chain`, the class table `charspot_classes`, and the canvas batching beside
// them) is a port to Rust of `manga_ocr_charspot_small/core.py` and
// `manga_ocr_charspot_small/backends/cuda.py` from the Hugging Face repository
// `muscgab/manga-ocr-charspot-small` at revision
// `72ca29202673880ca9c67b1c02c107535be4472b`, which are licensed under the Apache
// License, Version 2.0 (https://www.apache.org/licenses/LICENSE-2.0). Changed from the
// original: rewritten in Rust, the numpy arithmetic kept in the same dtypes, and the
// batched NMS, chain and canvas grouping run per crop on the host. This notice stays
// with the port. (The model's weights are CC BY-NC-SA 4.0 and are not part of this
// code.)

/// Fused [`charspot_canvas`] + CHW `f32` conversion directly into caller-owned `out`,
/// avoiding the intermediate RGB canvas allocation and copy. Returns `((cw, ch), (fx, fy))`.
pub fn charspot_chw_into(crop: &Rgb, out: &mut Vec<f32>) -> ((usize, usize), (f32, f32)) {
    let (s, rows, cols) = fit_grid(crop.height, crop.width, CHARSPOT_BUDGET);
    let s = s * CHARSPOT_CELL as f64 / 14.0;
    let (cw, ch) = (cols * CHARSPOT_CELL, rows * CHARSPOT_CELL);
    let rw = round(crop.width as f64 * s).clamp(1, cw);
    let rh = round(crop.height as f64 * s).clamp(1, ch);
    let small = resize(crop, rw, rh, Filter::Bicubic);
    let fill = border_median(&small);
    let (f0, f1, f2) = (f32::from(fill[0]), f32::from(fill[1]), f32::from(fill[2]));
    let plane = cw * ch;
    out.resize(3 * plane, 0.0);
    let (p0, rest) = out.split_at_mut(plane);
    let (p1, p2) = rest.split_at_mut(plane);
    for y in 0..rh {
        let src = small.data[y * rw * 3..(y + 1) * rw * 3].as_chunks::<3>().0;
        let row_off = y * cw;
        let d0 = &mut p0[row_off..row_off + cw];
        let d1 = &mut p1[row_off..row_off + cw];
        let d2 = &mut p2[row_off..row_off + cw];
        for (x, px) in src.iter().enumerate() {
            d0[x] = f32::from(px[0]);
            d1[x] = f32::from(px[1]);
            d2[x] = f32::from(px[2]);
        }
        if cw > rw {
            d0[rw..].fill(f0);
            d1[rw..].fill(f1);
            d2[rw..].fill(f2);
        }
    }
    if ch > rh {
        p0[rh * cw..].fill(f0);
        p1[rh * cw..].fill(f1);
        p2[rh * cw..].fill(f2);
    }
    let back = (
        (crop.width as f64 / rw as f64) as f32,
        (crop.height as f64 / rh as f64) as f32,
    );
    ((cw, ch), back)
}

/// charspot's input for a crop: the canvas, and the factors that take canvas pixels
/// back to crop pixels (`x`, `y`).
pub fn charspot_canvas(crop: &Rgb) -> (Rgb, (f32, f32)) {
    let (s, rows, cols) = fit_grid(crop.height, crop.width, CHARSPOT_BUDGET);
    let s = s * CHARSPOT_CELL as f64 / 14.0;
    let rw = round(crop.width as f64 * s).clamp(1, cols * CHARSPOT_CELL);
    let rh = round(crop.height as f64 * s).clamp(1, rows * CHARSPOT_CELL);
    let canvas = on_canvas(crop, (rw, rh), (cols * CHARSPOT_CELL, rows * CHARSPOT_CELL));
    let back = (
        (crop.width as f64 / rw as f64) as f32,
        (crop.height as f64 / rh as f64) as f32,
    );
    (canvas, back)
}

/// A character centre is a heat value strictly above this (`core.HEAT_THR`).
pub const CHARSPOT_HEAT_THR: f32 = 0.3;
/// A kept box removes another whose IoU with it is at least this (`core.NMS_IOU`).
pub const CHARSPOT_NMS_IOU: f32 = 0.2;
/// A box whose furigana score is at least this is dropped (`core.RUBY_THR`).
pub const CHARSPOT_RUBY_THR: f32 = 0.5;
/// The dense heads' stride in canvas pixels.
pub const CHARSPOT_STRIDE: usize = 8;

/// One crop's dense maps on its canvas: channel-major `height x width` cells at stride
/// 8; `heat` and `ruby` one channel each, `boxes` four (centre offsets `x`, `y` in
/// cells, then the log sizes `w`, `h` in cells).
#[derive(Debug, Clone, Copy)]
pub struct DenseMaps<'a> {
    pub heat: &'a [f32],
    pub boxes: &'a [f32],
    pub ruby: &'a [f32],
    pub height: usize,
    pub width: usize,
}

/// The characters charspot keeps in a crop, in NMS keep order: boxes
/// `[x0, y0, x1, y1]` in canvas pixels, their centre scores, and the geometry the tail
/// graph reads (centre `x`, `y`, width, height over the lower median of the larger
/// sides).
#[derive(Debug, Clone, PartialEq)]
pub struct Detected {
    pub boxes: Vec<[f32; 4]>,
    pub scores: Vec<f32>,
    pub geo: Vec<[f32; 4]>,
}

/// `exp` of an f32, correctly rounded to f32 (through f64), so it is the same on every
/// platform. numpy's own vectorised f32 `exp` is up to 2 ulp from this; the boxes then
/// differ in the last bit at most, far inside the route's 0.5 px tolerance.
fn exp_f32(x: f32) -> f32 {
    (f64::from(x).exp()) as f32
}

/// numpy's `clip(x, lo, None)`, which keeps a NaN.
fn clip_low(x: f32, lo: f32) -> f32 {
    if x < lo { lo } else { x }
}

/// numpy's `maximum` / `minimum`, which keep a NaN.
fn np_max(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else {
        a.max(b)
    }
}

fn np_min(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else {
        a.min(b)
    }
}

/// numpy's `argmax`: the first index of the largest value, or of the first NaN.
fn argmax(values: impl IntoIterator<Item = f32>) -> usize {
    let mut best = (0, f32::NEG_INFINITY);
    for (i, v) in values.into_iter().enumerate() {
        if v.is_nan() {
            return i;
        }
        if i == 0 || v > best.1 {
            best = (i, v);
        }
    }
    best.0
}

/// `core.detect` over the crop's own `h8 x w8` region in the top-left corner of its
/// canvas maps: the centres above the threshold in row-major order, their boxes
/// (centres `(j + dx) * 8` in f64, sizes `exp(s) * 8` in f32, then cast to f32), NMS
/// over all of them, then the furigana dropped. `None` when nothing is kept.
pub fn charspot_detect(maps: &DenseMaps, h8: usize, w8: usize) -> Option<Detected> {
    let (h8, w8) = (h8.min(maps.height), w8.min(maps.width));
    let plane = maps.height * maps.width;
    let stride = CHARSPOT_STRIDE as f64;
    let mut cells = Vec::new();
    let mut boxes = Vec::new();
    let mut scores = Vec::new();
    for i in 0..h8 {
        for j in 0..w8 {
            let k = i * maps.width + j;
            let score = maps.heat[k];
            if score > CHARSPOT_HEAT_THR {
                let ch = |c: usize| maps.boxes[c * plane + k];
                let cx = (j as f64 + f64::from(ch(0))) * stride;
                let cy = (i as f64 + f64::from(ch(1))) * stride;
                let w = exp_f32(ch(2)) * CHARSPOT_STRIDE as f32;
                let h = exp_f32(ch(3)) * CHARSPOT_STRIDE as f32;
                let (hw, hh) = (f64::from(w / 2.0), f64::from(h / 2.0));
                boxes.push([
                    (cx - hw) as f32,
                    (cy - hh) as f32,
                    (cx + hw) as f32,
                    (cy + hh) as f32,
                ]);
                scores.push(score);
                cells.push(k);
            }
        }
    }
    if cells.is_empty() {
        return None;
    }
    let keep: Vec<usize> = charspot_nms(&boxes, &scores)
        .into_iter()
        .filter(|&k| maps.ruby[cells[k]] < CHARSPOT_RUBY_THR)
        .collect();
    if keep.is_empty() {
        return None;
    }
    let kb: Vec<[f32; 4]> = keep.iter().map(|&k| boxes[k]).collect();
    let sc: Vec<f32> = keep.iter().map(|&k| scores[k]).collect();
    // The lower median of each box's larger side.
    let mut sides: Vec<f32> = kb
        .iter()
        .map(|b| np_max(b[2] - b[0], b[3] - b[1]))
        .collect();
    sides.sort_by(f32::total_cmp);
    let u = sides[(sides.len() - 1) / 2];
    let geo = kb
        .iter()
        .map(|b| {
            [
                (b[0] + b[2]) / 2.0 / u,
                (b[1] + b[3]) / 2.0 / u,
                clip_low(b[2] - b[0], 1.0) / u,
                clip_low(b[3] - b[1], 1.0) / u,
            ]
        })
        .collect();
    Some(Detected {
        boxes: kb,
        scores: sc,
        geo,
    })
}

/// Coordinate bound for the disjoint-box fast path in [`charspot_nms`]: when every used
/// coordinate satisfies `|c| <= 2^30` (which also rejects NaN and ±inf), coordinate
/// differences are at most `2^31` and two areas sum to at most `2^63`, so two boxes
/// apart on either axis always have `inter = ±0.0` and a finite positive denominator,
/// giving `iou = ±0.0` (never NaN, never >= `CHARSPOT_NMS_IOU`).
const CHARSPOT_NMS_FAST_BOUND: f32 = (1u32 << 30) as f32;

/// `core.nms`: boxes by score, descending, equal scores in their order (numpy's stable
/// sort); each kept box removes every later one whose IoU with it is at least 0.2
/// (`1e-6` added to the union, in f32) or whose centre lies within a quarter of the
/// kept box's sides of its centre. The kept boxes' indices, in keep order.
pub fn charspot_nms(boxes: &[[f32; 4]], scores: &[f32]) -> Vec<usize> {
    let count = boxes.len().min(scores.len());
    let mut order: Vec<usize> = (0..count).collect();
    // `argsort(-s, kind="stable")`: NaN scores last, as numpy sorts them.
    order.sort_by(|&a, &b| {
        let (x, y) = (-scores[a], -scores[b]);
        match (x.is_nan(), y.is_nan()) {
            (false, false) => x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal),
            (a, b) => a.cmp(&b),
        }
    });
    let bounded = boxes[..count]
        .iter()
        .all(|b| b.iter().all(|c| c.abs() <= CHARSPOT_NMS_FAST_BOUND));
    let areas: Vec<f32> = boxes[..count]
        .iter()
        .map(|b| clip_low(b[2] - b[0], 0.0) * clip_low(b[3] - b[1], 0.0))
        .collect();
    let centres: Vec<(f32, f32)> = boxes[..count]
        .iter()
        .map(|b| ((b[0] + b[2]) * 0.5, (b[1] + b[3]) * 0.5))
        .collect();
    let mut alive = vec![true; order.len()];
    let mut keep = Vec::new();
    if bounded {
        for i in 0..order.len() {
            if !alive[i] {
                continue;
            }
            let ki = order[i];
            let a = &boxes[ki];
            let area_a = areas[ki];
            let (acx, acy) = centres[ki];
            let (hx, hy) = ((a[2] - a[0]) * 0.25, (a[3] - a[1]) * 0.25);
            keep.push(ki);
            for (j, live) in alive.iter_mut().enumerate().skip(i + 1) {
                if !*live {
                    continue;
                }
                let kj = order[j];
                let b = &boxes[kj];
                let (bcx, bcy) = centres[kj];
                if ((bcx - acx).abs() <= hx) & ((bcy - acy).abs() <= hy) {
                    *live = false;
                    continue;
                }
                // Bitwise OR keeps the four axis checks branchless so there is one
                // highly predictable branch instead of four data-dependent ones.
                if (a[2] <= b[0]) | (b[2] <= a[0]) | (a[3] <= b[1]) | (b[3] <= a[1]) {
                    continue;
                }
                let inter = clip_low(a[2].min(b[2]) - a[0].max(b[0]), 0.0)
                    * clip_low(a[3].min(b[3]) - a[1].max(b[1]), 0.0);
                let iou = inter / (area_a + areas[kj] - inter + 1e-6);
                if iou >= CHARSPOT_NMS_IOU {
                    *live = false;
                }
            }
        }
    } else {
        for i in 0..order.len() {
            if !alive[i] {
                continue;
            }
            let ki = order[i];
            let a = &boxes[ki];
            let area_a = areas[ki];
            let (acx, acy) = centres[ki];
            let (hx, hy) = ((a[2] - a[0]) * 0.25, (a[3] - a[1]) * 0.25);
            keep.push(ki);
            for (j, live) in alive.iter_mut().enumerate().skip(i + 1) {
                if !*live {
                    continue;
                }
                let kj = order[j];
                let b = &boxes[kj];
                let (bcx, bcy) = centres[kj];
                if (bcx - acx).abs() <= hx && (bcy - acy).abs() <= hy {
                    *live = false;
                    continue;
                }
                let inter = clip_low(np_min(a[2], b[2]) - np_max(a[0], b[0]), 0.0)
                    * clip_low(np_min(a[3], b[3]) - np_max(a[1], b[1]), 0.0);
                let iou = inter / (area_a + areas[kj] - inter + 1e-6);
                // numpy's `~(iou < thr)`: a NaN IoU suppresses too.
                if iou >= CHARSPOT_NMS_IOU || iou.is_nan() {
                    *live = false;
                }
            }
        }
    }
    keep
}

/// `core.chain`: the reading order of `n = start.len()` characters (`pair` row-major
/// `n x n`, `pair[a * n + b]` the score of `b` following `a`). Start at the best start
/// score, follow the best unused successor, and restart at the best unused start when
/// `end[cur]` is strictly greater than that successor's score. Ties go to the first
/// index, as numpy's `argmax`.
pub fn charspot_chain(pair: &[f32], start: &[f32], end: &[f32]) -> Vec<usize> {
    charspot_chain_strided(pair, start.len(), start, end)
}

/// [`charspot_chain`] reading directly from a strided `n x stride` `pair` matrix (zero copy).
pub fn charspot_chain_strided(
    pair: &[f32],
    stride: usize,
    start: &[f32],
    end: &[f32],
) -> Vec<usize> {
    let n = start.len();
    if n == 0 {
        return Vec::new();
    }
    // The reference's walk, term for term (numpy `argmax` over the whole row with the
    // used entries at -inf: a NaN wins at its first index, ties go to the first index).
    let mut used = vec![false; n];
    let mut cur = argmax(start.iter().copied());
    let mut seq = Vec::with_capacity(n);
    seq.push(cur);
    used[cur] = true;
    while seq.len() < n {
        let row = &pair[cur * stride..cur * stride + n];
        let next = |k: usize| if used[k] { f32::NEG_INFINITY } else { row[k] };
        let mut j = argmax((0..n).map(next));
        if end[cur] > next(j) {
            let rest: Vec<usize> = (0..n).filter(|&k| !used[k]).collect();
            j = rest[argmax(rest.iter().map(|&k| start[k]))];
        }
        seq.push(j);
        used[j] = true;
        cur = j;
    }
    seq
}

/// charspot's class table (`core.load_vocab`): the vocabulary's characters padded with
/// `""` to [`CHARSPOT_CLASSES`], then the tate-chu-yoko glyphs, every pair and then
/// every triple of `!` and `?`. An error when the vocabulary is longer than that.
pub fn charspot_classes(mut characters: Vec<String>) -> Result<Vec<String>, String> {
    if characters.len() > CHARSPOT_CLASSES {
        return Err(format!(
            "{} characters, more than {CHARSPOT_CLASSES}",
            characters.len()
        ));
    }
    characters.resize(CHARSPOT_CLASSES, String::new());
    let marks = ['!', '?'];
    for a in marks {
        for b in marks {
            characters.push([a, b].iter().collect());
        }
    }
    for a in marks {
        for b in marks {
            for c in marks {
                characters.push([a, b, c].iter().collect());
            }
        }
    }
    Ok(characters)
}

/// The canvas sides charspot's crops are batched on, in cells (`backends/cuda.py`'s
/// `LADDER`): a crop's canvas is zero-padded up to the first of these on each side.
pub const CHARSPOT_LADDER: [usize; 17] = [
    1, 2, 3, 4, 6, 8, 11, 14, 20, 28, 40, 56, 80, 112, 160, 196, 256,
];
/// The cost of one more dense call, in padded cells (`MERGE_OVERHEAD`): two canvas
/// groups merge onto one larger canvas when that saves more than it pads.
pub const CHARSPOT_MERGE_OVERHEAD: usize = 1024;
/// Crops per dense call at most (the authors' `max_batch` on a GPU of 4 GB or more).
pub const CHARSPOT_MAX_BATCH: usize = 64;
/// Rows x characters² per tail call at most (`tail_budget`): it bounds the tail's
/// `[rows, n, n, d]` pair tensor.
pub const CHARSPOT_TAIL_BUDGET: usize = 1 << 18;
/// Rows per tail call at most (`ROWS_PER_TAIL`).
pub const CHARSPOT_ROWS_PER_TAIL: usize = 512;

/// The canvas a crop of `h_px x w_px` is batched on (`backends/cuda.py`'s `canvas`):
/// each side `16 * v` for the first ladder value `v >= px / 16` (floor division, as
/// the authors'). charspot's own canvases are whole cells of at most 256 cells, so the
/// ladder always has a value; past it (which the authors' code would not accept) the
/// side stays `16 * (px / 16)`.
pub fn charspot_canvas_size(h_px: usize, w_px: usize) -> (usize, usize) {
    let up = |px: usize| {
        let cells = px / CHARSPOT_CELL;
        CHARSPOT_CELL
            * CHARSPOT_LADDER
                .iter()
                .copied()
                .find(|&v| v >= cells)
                .unwrap_or(cells)
    };
    (up(h_px), up(w_px))
}

/// The authors' `CudaBackend.batches` without the CUDA-graph canvases: the crops
/// (`shapes`, canvas `(height, width)` in pixels) grouped by [`charspot_canvas_size`]
/// in first-seen order; then, while any pair of groups gains from it, the pair with
/// the largest gain (the first such pair on a tie) merges onto the larger of each side,
/// where `cost(hw, n) = 1024 + n * h * w / 256` (in f64, as the authors' Python) and a
/// merge never holds more than `max_batch` crops; then each group cut into chunks of
/// `max_batch`. Each batch: the crops' indices and the canvas `(height, width)`.
pub fn canvas_batches(
    shapes: &[(usize, usize)],
    max_batch: usize,
) -> Vec<(Vec<usize>, (usize, usize))> {
    let max_batch = max_batch.max(1);
    let mut groups: Vec<((usize, usize), Vec<usize>)> = Vec::new();
    for (i, &(h, w)) in shapes.iter().enumerate() {
        let hw = charspot_canvas_size(h, w);
        match groups.iter_mut().find(|(g, _)| *g == hw) {
            Some((_, idx)) => idx.push(i),
            None => groups.push((hw, vec![i])),
        }
    }
    let cell2 = (CHARSPOT_CELL * CHARSPOT_CELL) as f64;
    let cost = |hw: (usize, usize), n: usize| {
        CHARSPOT_MERGE_OVERHEAD as f64 + (n * hw.0 * hw.1) as f64 / cell2
    };
    loop {
        let mut best: Option<(f64, usize, usize, (usize, usize))> = None;
        for a in 0..groups.len() {
            for b in a + 1..groups.len() {
                let ((ha, ia), (hb, ib)) = (&groups[a], &groups[b]);
                if ia.len() + ib.len() > max_batch {
                    continue;
                }
                let m = (ha.0.max(hb.0), ha.1.max(hb.1));
                let gain = cost(*ha, ia.len()) + cost(*hb, ib.len()) - cost(m, ia.len() + ib.len());
                if gain > 0.0 && best.is_none_or(|(g, ..)| gain > g) {
                    best = Some((gain, a, b, m));
                }
            }
        }
        let Some((_, a, b, m)) = best else { break };
        let (_, moved) = groups.remove(b);
        groups[a].0 = m;
        groups[a].1.extend(moved);
    }
    groups
        .into_iter()
        .flat_map(|(hw, idx)| {
            idx.chunks(max_batch)
                .map(|c| (c.to_vec(), hw))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The crops' rows grouped into tail calls, as the authors' `infer` does
/// (`backends/cuda.py`): the rows with characters (`counts[i] > 0`), most characters
/// first (a stable sort, so equal counts keep their order); each part takes its first
/// row whatever its size, then the next rows while it holds fewer than `rows_max` and
/// `(rows + 1) * n0²` stays within `budget`, `n0` the part's first count. A row with
/// more than 512 characters (whose `n0²` alone is over 2^18) is a part of its own and
/// still runs. Each part: indices into `counts`.
pub fn tail_parts(counts: &[usize], budget: usize, rows_max: usize) -> Vec<Vec<usize>> {
    let mut rows: Vec<usize> = (0..counts.len()).filter(|&i| counts[i] > 0).collect();
    rows.sort_by_key(|&i| std::cmp::Reverse(counts[i]));
    let mut parts = Vec::new();
    let mut rest = &rows[..];
    while let Some(&first) = rest.first() {
        let n0 = counts[first];
        let mut len = 1;
        while len < rest.len()
            && len < rows_max
            && (len + 1).saturating_mul(n0).saturating_mul(n0) <= budget
        {
            len += 1;
        }
        parts.push(rest[..len].to_vec());
        rest = &rest[len..];
    }
    parts
}

/// The characters a tail part's boxes, geometry and mask are padded to: `max(2, n0)`,
/// since the tail graph takes `N >= 2`. The padding is geometry `1.0` and mask `false`,
/// as the authors pad (`geo = torch.ones`, `mask = torch.zeros`).
pub fn charspot_tail_width(n0: usize) -> usize {
    n0.max(2)
}

/// The crops per dense call: [`CHARSPOT_MAX_BATCH`] when nothing caps it (`None`, the
/// package's own maximum), else the cap (a small GPU's) within `1..=64`.
pub fn charspot_batch_cap(max_batch: Option<u32>) -> usize {
    match max_batch {
        None => CHARSPOT_MAX_BATCH,
        Some(n) => usize::try_from(n)
            .unwrap_or(usize::MAX)
            .clamp(1, CHARSPOT_MAX_BATCH),
    }
}

// The rest of this section is Bunko's own: the libtorch route's host side around the
// ported decode (dense and tail inputs, and reading a tail part's outputs).

/// The characters the tail graph takes per row at most (its `N`): 256 cells hold at most
/// 1,024 stride-8 centres, so a prepared crop never has more. A crop that did would be
/// read on the CPU route.
pub const CHARSPOT_MAX_CHARS: usize = 1024;
/// The dense graph's smallest canvas side in pixels (2 cells): a batch canvas with a
/// 1-cell side is widened to it, which leaves the crop's own maps as they are (the graph
/// masks each crop to its `hw`).
pub const CHARSPOT_MIN_CANVAS: usize = 2 * CHARSPOT_CELL;

/// The `(height, width)` in pixels of the canvas [`charspot_canvas`] draws for a
/// `height x width` crop, without drawing it.
pub fn charspot_canvas_hw(height: usize, width: usize) -> (usize, usize) {
    let (_, rows, cols) = fit_grid(height, width, CHARSPOT_BUDGET);
    (rows * CHARSPOT_CELL, cols * CHARSPOT_CELL)
}

/// One dense call's inputs: `img` `[len, 3, height, width]` (the canvases' bytes as
/// they are, 0..255, red plane first, zero-padded right and below) and `hw` `[len, 2]`
/// (each canvas's own height and width in pixels).
#[derive(Debug, Clone, PartialEq)]
pub struct DenseInput {
    pub len: usize,
    pub height: usize,
    pub width: usize,
    pub img: Vec<f32>,
    pub hw: Vec<i64>,
}

/// The canvases of one batch ([`canvas_batches`]) on its `canvas` `(height, width)`,
/// each side at least [`CHARSPOT_MIN_CANVAS`] and at least every canvas's own.
pub fn charspot_dense_input(canvases: &[&Rgb], canvas: (usize, usize)) -> DenseInput {
    let height = canvases
        .iter()
        .map(|c| c.height)
        .fold(canvas.0.max(CHARSPOT_MIN_CANVAS), usize::max);
    let width = canvases
        .iter()
        .map(|c| c.width)
        .fold(canvas.1.max(CHARSPOT_MIN_CANVAS), usize::max);
    let plane = height * width;
    let mut img = vec![0.0f32; canvases.len() * 3 * plane];
    let mut hw = Vec::with_capacity(2 * canvases.len());
    for (r, c) in canvases.iter().enumerate() {
        hw.extend([c.height as i64, c.width as i64]);
        let item = &mut img[r * 3 * plane..(r + 1) * 3 * plane];
        let (p0, rest) = item.split_at_mut(plane);
        let (p1, p2) = rest.split_at_mut(plane);
        for y in 0..c.height {
            let src = c.data[y * c.width * 3..(y + 1) * c.width * 3]
                .as_chunks::<3>()
                .0;
            let row_off = y * width;
            let d0 = &mut p0[row_off..row_off + c.width];
            let d1 = &mut p1[row_off..row_off + c.width];
            let d2 = &mut p2[row_off..row_off + c.width];
            for (x, px) in src.iter().enumerate() {
                d0[x] = f32::from(px[0]);
                d1[x] = f32::from(px[1]);
                d2[x] = f32::from(px[2]);
            }
        }
    }
    DenseInput {
        len: canvases.len(),
        height,
        width,
        img,
        hw,
    }
}

/// Row `row` of a dense call's maps copied to the host as `[len, 6, height, width]`
/// (heat, the 4 box channels, ruby, in that order).
pub fn charspot_batch_maps(maps: &[f32], row: usize, height: usize, width: usize) -> DenseMaps<'_> {
    let plane = height * width;
    let m = &maps[row * 6 * plane..(row + 1) * 6 * plane];
    DenseMaps {
        heat: &m[..plane],
        boxes: &m[plane..5 * plane],
        ruby: &m[5 * plane..],
        height,
        width,
    }
}

/// A batch's tail calls from its crops' kept counts: the parts ([`tail_parts`] with the
/// authors' budget and row cap) over the crops the tail graph takes, and the crops with
/// more than [`CHARSPOT_MAX_CHARS`] characters, which it does not (they read on the CPU
/// route). Crops with no characters are in neither.
pub fn charspot_tail_plan(counts: &[usize]) -> (Vec<Vec<usize>>, Vec<usize>) {
    let over: Vec<usize> = (0..counts.len())
        .filter(|&i| counts[i] > CHARSPOT_MAX_CHARS)
        .collect();
    let fits: Vec<usize> = counts
        .iter()
        .map(|&n| if n > CHARSPOT_MAX_CHARS { 0 } else { n })
        .collect();
    (
        tail_parts(&fits, CHARSPOT_TAIL_BUDGET, CHARSPOT_ROWS_PER_TAIL),
        over,
    )
}

/// One tail call's inputs for a part's rows: `boxes` and `geo` `[rows, width, 4]` and
/// `mask` `[rows, width]`, `width` [`charspot_tail_width`] of the longest row; a row's
/// characters first, then padding (boxes 0, geo 1, mask false, as the authors pad).
#[derive(Debug, Clone, PartialEq)]
pub struct TailInput {
    pub rows: usize,
    pub width: usize,
    pub boxes: Vec<f32>,
    pub geo: Vec<f32>,
    pub mask: Vec<bool>,
}

pub fn charspot_tail_input(part: &[&Detected]) -> TailInput {
    let width = charspot_tail_width(part.iter().map(|d| d.boxes.len()).max().unwrap_or(0));
    let mut t = TailInput {
        rows: part.len(),
        width,
        boxes: vec![0.0; part.len() * width * 4],
        geo: vec![1.0; part.len() * width * 4],
        mask: vec![false; part.len() * width],
    };
    for (p, d) in part.iter().enumerate() {
        for (k, (b, g)) in d.boxes.iter().zip(&d.geo).enumerate() {
            let at = (p * width + k) * 4;
            t.boxes[at..at + 4].copy_from_slice(b);
            t.geo[at..at + 4].copy_from_slice(g);
            t.mask[p * width + k] = true;
        }
    }
    t
}

/// A crop's characters as the cdylib answers them: `(text, [(char, box, score)])`.
pub type CharspotChars = (String, Vec<(String, [f32; 4], f32)>);

/// One crop's characters in reading order `seq`: class `ids[k]` from `classes` (an id
/// outside the table writes `""`, as the ONNX route), box `det.boxes[k]` times `back`
/// (`x`, `y`: canvas pixels back to crop pixels), score `det.scores[k]`. The text is the
/// characters joined, so it always equals what the characters say.
pub fn charspot_chars(
    seq: &[usize],
    ids: &[i64],
    det: &Detected,
    classes: &[String],
    back: (f32, f32),
) -> CharspotChars {
    let (fx, fy) = back;
    let chars: Vec<(String, [f32; 4], f32)> = seq
        .iter()
        .map(|&k| {
            let c = usize::try_from(ids[k])
                .ok()
                .and_then(|id| classes.get(id))
                .cloned()
                .unwrap_or_default();
            let b = det.boxes[k];
            (
                c,
                [b[0] * fx, b[1] * fy, b[2] * fx, b[3] * fy],
                det.scores[k],
            )
        })
        .collect();
    (chars.iter().map(|(c, ..)| c.as_str()).collect(), chars)
}

/// A tail call's outputs (`ids`, `start`, `end` `[rows, width]`, `pair`
/// `[rows, width, width]`, row-major, as copied to the host) read back per row of the
/// part: each row's own `n` characters only (its `n x n` corner of `pair`), chained
/// ([`charspot_chain`]) and named ([`charspot_chars`]) with its crop's `back` factors.
#[allow(clippy::too_many_arguments)]
pub fn charspot_part_chars(
    part: &[&Detected],
    width: usize,
    ids: &[i64],
    pair: &[f32],
    start: &[f32],
    end: &[f32],
    classes: &[String],
    backs: &[(f32, f32)],
) -> Vec<CharspotChars> {
    part.iter()
        .zip(backs)
        .enumerate()
        .map(|(p, (det, &back))| {
            let n = det.boxes.len();
            let row = p * width;
            let sq = &pair[p * width * width..(p + 1) * width * width];
            let seq = charspot_chain_strided(sq, width, &start[row..row + n], &end[row..row + n]);
            charspot_chars(&seq, &ids[row..row + n], det, classes, back)
        })
        .collect()
}

// --- nar-small ---------------------------------------------------------------

/// nar-small's inputs for a crop: the patches `[324, 588]` (each a 14 x 14 patch, red
/// plane first, normalised), which of them are crop (`V`), their rows and columns, and
/// the grid's size `(rows, columns)`.
#[derive(Clone, Debug, PartialEq)]
pub struct NarInput {
    pub patches: Vec<f32>,
    pub valid: Vec<f32>,
    pub rows: Vec<i32>,
    pub cols: Vec<i32>,
    pub grid: (usize, usize),
}

const NAR_LUTS: [[f32; 256]; 3] = {
    let mut t = [[0.0f32; 256]; 3];
    let mut ch = 0;
    while ch < 3 {
        let mut v = 0;
        while v < 256 {
            t[ch][v] = (v as f32 / 255.0 - NAR_MEAN[ch]) / NAR_STD[ch];
            v += 1;
        }
        ch += 1;
    }
    t
};

/// Write one non-empty crop's nar-small patches directly into caller-owned batch slices,
/// fusing `on_canvas` so no intermediate RGB canvas is allocated. Returns `(rows, cols)`.
fn fill_nar_crop(
    crop: &Rgb,
    patches: &mut [f32],
    valid: &mut [f32],
    prow: &mut [i32],
    pcol: &mut [i32],
) -> (usize, usize) {
    let (s, rows, cols) = fit_grid(crop.height, crop.width, NAR_BUDGET);
    let rw = round(crop.width as f64 * s).clamp(1, cols * NAR_PATCH);
    let rh = round(crop.height as f64 * s).clamp(1, rows * NAR_PATCH);
    let small = resize(crop, rw, rh, Filter::Bicubic);
    let fill = border_median(&small);
    let fill_lut = [
        NAR_LUTS[0][fill[0] as usize],
        NAR_LUTS[1][fill[1] as usize],
        NAR_LUTS[2][fill[2] as usize],
    ];
    let feat = 3 * NAR_PATCH * NAR_PATCH;
    let plane = NAR_PATCH * NAR_PATCH;
    for r in 0..rows {
        let y0 = r * NAR_PATCH;
        let y_inside = y0 + NAR_PATCH <= rh;
        for c in 0..cols {
            let x0 = c * NAR_PATCH;
            let n = r * cols + c;
            valid[n] = 1.0;
            prow[n] = r as i32;
            pcol[n] = c as i32;
            let patch = &mut patches[n * feat..(n + 1) * feat];
            let (p0, rest) = patch.split_at_mut(plane);
            let (p1, p2) = rest.split_at_mut(plane);
            if y_inside && x0 + NAR_PATCH <= rw {
                // Interior fast path: every pixel lies inside `small`.
                for py in 0..NAR_PATCH {
                    let srow = &small.data[((y0 + py) * rw + x0) * 3..][..NAR_PATCH * 3];
                    let d0 = &mut p0[py * NAR_PATCH..(py + 1) * NAR_PATCH];
                    let d1 = &mut p1[py * NAR_PATCH..(py + 1) * NAR_PATCH];
                    let d2 = &mut p2[py * NAR_PATCH..(py + 1) * NAR_PATCH];
                    for (px, s) in srow.as_chunks::<3>().0.iter().enumerate() {
                        d0[px] = NAR_LUTS[0][s[0] as usize];
                        d1[px] = NAR_LUTS[1][s[1] as usize];
                        d2[px] = NAR_LUTS[2][s[2] as usize];
                    }
                }
            } else {
                // Border patch: fill pixels past `(rw, rh)` with `fill_lut`.
                let x_valid = rw.saturating_sub(x0).min(NAR_PATCH);
                for py in 0..NAR_PATCH {
                    let d0 = &mut p0[py * NAR_PATCH..(py + 1) * NAR_PATCH];
                    let d1 = &mut p1[py * NAR_PATCH..(py + 1) * NAR_PATCH];
                    let d2 = &mut p2[py * NAR_PATCH..(py + 1) * NAR_PATCH];
                    if y0 + py < rh && x_valid > 0 {
                        let srow = &small.data[((y0 + py) * rw + x0) * 3..][..x_valid * 3];
                        for (px, s) in srow.as_chunks::<3>().0.iter().enumerate() {
                            d0[px] = NAR_LUTS[0][s[0] as usize];
                            d1[px] = NAR_LUTS[1][s[1] as usize];
                            d2[px] = NAR_LUTS[2][s[2] as usize];
                        }
                        if x_valid < NAR_PATCH {
                            d0[x_valid..].fill(fill_lut[0]);
                            d1[x_valid..].fill(fill_lut[1]);
                            d2[x_valid..].fill(fill_lut[2]);
                        }
                    } else {
                        d0.fill(fill_lut[0]);
                        d1.fill(fill_lut[1]);
                        d2.fill(fill_lut[2]);
                    }
                }
            }
        }
    }
    (rows, cols)
}

/// Fill caller-reused scratch buffers for one non-empty `nar-small` crop, zeroing only
/// unused padding slots `[rows*cols..NAR_BUDGET]`. Returns `(rows, cols)`.
pub fn fill_nar_scratch(
    crop: &Rgb,
    patches: &mut Vec<f32>,
    valid: &mut Vec<f32>,
    prow: &mut Vec<i32>,
    pcol: &mut Vec<i32>,
) -> (usize, usize) {
    let feat = 3 * NAR_PATCH * NAR_PATCH;
    patches.resize(NAR_BUDGET * feat, 0.0);
    valid.resize(NAR_BUDGET, 0.0);
    prow.resize(NAR_BUDGET, 0);
    pcol.resize(NAR_BUDGET, 0);
    let (rows, cols) = fill_nar_crop(crop, patches, valid, prow, pcol);
    let used = rows * cols;
    if used < NAR_BUDGET {
        patches[used * feat..].fill(0.0);
        valid[used..].fill(0.0);
        prow[used..].fill(0);
        pcol[used..].fill(0);
    }
    (rows, cols)
}

/// nar-small's inputs for one non-empty crop.
pub fn nar_input(crop: &Rgb) -> NarInput {
    let feat = 3 * NAR_PATCH * NAR_PATCH;
    let mut patches = vec![0.0f32; NAR_BUDGET * feat];
    let mut valid = vec![0.0f32; NAR_BUDGET];
    let mut prow = vec![0i32; NAR_BUDGET];
    let mut pcol = vec![0i32; NAR_BUDGET];
    let grid = fill_nar_crop(crop, &mut patches, &mut valid, &mut prow, &mut pcol);
    NarInput {
        patches,
        valid,
        rows: prow,
        cols: pcol,
        grid,
    }
}

/// A page's crops through nar-small in batches: the non-empty crops (`kept`, crop
/// indices in order) cut into runs of at most a package's largest batch, and each
/// crop's text. Empty crops get no input and no model call: they read `""` in their
/// place. The libtorch route feeds the kept crops' inputs in order, runs a batch when
/// [`chunk_ending_at`](Self::chunk_ending_at) says one is complete, and hands its ids
/// to [`fill`](Self::fill).
#[derive(Clone, Debug)]
pub struct NarBatches {
    /// The indices of the non-empty crops, in order.
    pub kept: Vec<usize>,
    chunks: Vec<Range<usize>>,
    texts: Vec<String>,
}

impl NarBatches {
    /// The plan for `crops` in batches of at most `max` (0 counts as 1).
    pub fn new(crops: &[&Rgb], max: usize) -> Self {
        let kept: Vec<usize> = (0..crops.len()).filter(|&i| !empty(crops[i])).collect();
        Self {
            chunks: batches(kept.len(), max),
            texts: vec![String::new(); crops.len()],
            kept,
        }
    }

    /// The batch (a range of positions in `kept`) that kept crop `k` completes, if any.
    pub fn chunk_ending_at(&self, k: usize) -> Option<Range<usize>> {
        self.chunks.iter().find(|r| r.end == k + 1).cloned()
    }

    /// Write batch `chunk`'s texts from its ids (`NAR_SLOTS` per crop, in the batch's
    /// order) into the crops it covers. Ids of another length are an error.
    pub fn fill(
        &mut self,
        chunk: Range<usize>,
        ids: &[i64],
        characters: &[String],
    ) -> Result<(), String> {
        let slots = self
            .kept
            .get(chunk.clone())
            .ok_or_else(|| format!("no batch {chunk:?} among {} crops", self.kept.len()))?;
        if ids.len() != slots.len() * NAR_SLOTS {
            return Err(format!(
                "nar-small returned {} ids for {} crops, not {} each",
                ids.len(),
                slots.len(),
                NAR_SLOTS
            ));
        }
        for (&slot, row) in slots.iter().zip(ids.chunks(NAR_SLOTS)) {
            self.texts[slot] = nar_text(row, characters);
        }
        Ok(())
    }

    /// One text per crop, in crop order.
    pub fn into_texts(self) -> Vec<String> {
        self.texts
    }
}

/// A batch of nar-small inputs, row-major: `patches` `[len, 324, 588]`, `valid`,
/// `rows`, `cols` `[len, 324]`, and each crop's grid as `heights` / `widths` `[len]`.
#[derive(Clone, Debug, PartialEq)]
pub struct NarBatch {
    pub len: usize,
    pub patches: Vec<f32>,
    pub valid: Vec<f32>,
    pub rows: Vec<i32>,
    pub cols: Vec<i32>,
    pub heights: Vec<i32>,
    pub widths: Vec<i32>,
}

/// The inputs back to back, in their order.
pub fn nar_batch(inputs: &[&NarInput]) -> NarBatch {
    let len = inputs.len();
    let feat = 3 * NAR_PATCH * NAR_PATCH;
    let mut b = NarBatch {
        len,
        patches: Vec::with_capacity(len * NAR_BUDGET * feat),
        valid: Vec::with_capacity(len * NAR_BUDGET),
        rows: Vec::with_capacity(len * NAR_BUDGET),
        cols: Vec::with_capacity(len * NAR_BUDGET),
        heights: Vec::with_capacity(len),
        widths: Vec::with_capacity(len),
    };
    for i in inputs {
        b.patches.extend_from_slice(&i.patches);
        b.valid.extend_from_slice(&i.valid);
        b.rows.extend_from_slice(&i.rows);
        b.cols.extend_from_slice(&i.cols);
        b.heights.push(i.grid.0 as i32);
        b.widths.push(i.grid.1 as i32);
    }
    b
}

/// The text of one crop's ids: the end mark is the id after the last character and the
/// text stops there; an id outside the vocabulary writes nothing.
pub fn nar_text(ids: &[i64], characters: &[String]) -> String {
    let end = characters.len() as i64;
    ids.iter()
        .take_while(|&&i| i != end)
        .filter_map(|&i| usize::try_from(i).ok().and_then(|i| characters.get(i)))
        .map(String::as_str)
        .collect()
}

/// `0..n` cut into consecutive ranges of at most `max` (a package's largest batch).
pub fn batches(n: usize, max: usize) -> Vec<Range<usize>> {
    let max = max.max(1);
    (0..n)
        .step_by(max)
        .map(|start| start..(start + max).min(n))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nar_text_stops_at_the_end_id() {
        let chars: Vec<String> = ["a", "b"].map(String::from).to_vec();
        assert_eq!(nar_text(&[1, 7, 0, 2, 1], &chars), "ba");
        assert_eq!(nar_text(&[], &chars), "");
    }

    #[test]
    fn batches_split_at_the_package_max() {
        assert_eq!(batches(130, 64), vec![0..64, 64..128, 128..130]);
        assert_eq!(batches(64, 64), vec![0..64]);
        assert!(batches(0, 64).is_empty());
    }

    /// Empty crops get no input and read `""` in their place; the rest are read in
    /// batches of the package's largest size, each text landing on its own crop.
    #[test]
    fn nar_batches_skip_empty_crops_and_keep_crop_order() {
        let blank = Rgb {
            width: 0,
            height: 0,
            data: vec![],
        };
        // A box of zero width (or height) only is empty too.
        let line = Rgb {
            width: 0,
            height: 5,
            data: vec![],
        };
        let ink = Rgb {
            width: 20,
            height: 40,
            data: vec![30; 20 * 40 * 3],
        };
        assert!(empty(&blank) && empty(&line));
        assert!(!empty(&ink));
        let crops = [&blank, &ink, &line, &ink, &ink, &blank, &ink];
        let chars: Vec<String> = ["a", "b", "c", "d", "e", "f", "g"]
            .map(String::from)
            .to_vec();
        let mut plan = NarBatches::new(&crops, 2);
        assert_eq!(plan.kept, vec![1, 3, 4, 6]);
        // The run the libtorch route makes: one batch per complete chunk of kept crops,
        // each crop's ids naming its own index (and the end mark after it).
        let mut runs = Vec::new();
        for k in 0..plan.kept.len() {
            let Some(chunk) = plan.chunk_ending_at(k) else {
                continue;
            };
            let mut ids = Vec::new();
            for &i in &plan.kept[chunk.clone()] {
                let mut row = vec![chars.len() as i64; NAR_SLOTS];
                row[0] = i as i64;
                ids.extend(row);
            }
            runs.push(chunk.clone());
            plan.fill(chunk, &ids, &chars).unwrap();
        }
        assert_eq!(runs, vec![0..2, 2..4]);
        assert_eq!(plan.into_texts(), ["", "b", "", "d", "e", "", "g"]);

        // Only empty crops: no batch at all.
        let none = NarBatches::new(&[&blank, &line], 64);
        assert!(none.kept.is_empty() && none.chunk_ending_at(0).is_none());
        assert_eq!(none.into_texts(), ["", ""]);

        // Ids of the wrong length for the batch are refused.
        let mut plan = NarBatches::new(&[&ink, &ink], 64);
        let chunk = plan.chunk_ending_at(1).unwrap();
        assert!(plan.fill(chunk.clone(), &[0; NAR_SLOTS], &chars).is_err());
        assert!(plan.fill(5..6, &[0; NAR_SLOTS], &chars).is_err());
    }

    #[test]
    fn a_batch_is_its_inputs_back_to_back() {
        let a = nar_input(&Rgb {
            width: 20,
            height: 40,
            data: vec![200; 20 * 40 * 3],
        });
        let b = nar_input(&Rgb {
            width: 90,
            height: 30,
            data: vec![10; 90 * 30 * 3],
        });
        let nb = nar_batch(&[&a, &b]);
        assert_eq!(nb.len, 2);
        assert_eq!(nb.patches.len(), 2 * NAR_BUDGET * 3 * NAR_PATCH * NAR_PATCH);
        assert_eq!(&nb.patches[..a.patches.len()], &a.patches[..]);
        assert_eq!(&nb.valid[NAR_BUDGET..], &b.valid[..]);
        assert_eq!(nb.heights, vec![a.grid.0 as i32, b.grid.0 as i32]);
        assert_eq!(nb.widths, vec![a.grid.1 as i32, b.grid.1 as i32]);
    }

    #[test]
    fn the_grid_is_the_largest_that_fits_the_budget() {
        // A square crop fills the budget exactly: 16 x 16 cells, 18 x 18 patches.
        let (_, rows, cols) = fit_grid(100, 100, CHARSPOT_BUDGET);
        assert_eq!((rows, cols), (16, 16));
        let (_, rows, cols) = fit_grid(100, 100, NAR_BUDGET);
        assert_eq!((rows, cols), (18, 18));
        // A column four times as tall as wide.
        let (s, rows, cols) = fit_grid(400, 100, CHARSPOT_BUDGET);
        assert!(
            rows * cols <= CHARSPOT_BUDGET && rows > 3 * cols,
            "{rows}x{cols}"
        );
        // One step further would not fit.
        let cells = |v: usize, s: f64| (v as f64 * s / 14.0).ceil() as usize;
        assert!(cells(400, s * 1.01) * cells(100, s * 1.01) > CHARSPOT_BUDGET);
    }

    #[test]
    fn the_canvas_holds_the_crop_in_the_corner_on_its_border_median() {
        // 4 x 2, all border: red 10/20/30/40 on top, 50/60/70/80 below.
        let mut data = Vec::new();
        for v in [10u8, 20, 30, 40, 50, 60, 70, 80] {
            data.extend_from_slice(&[v, 0, 255]);
        }
        let crop = Rgb {
            width: 4,
            height: 2,
            data,
        };
        let canvas = on_canvas(&crop, (4, 2), (6, 3));
        assert_eq!((canvas.width, canvas.height), (6, 3));
        assert_eq!(canvas.px(0, 0), [10, 0, 255]);
        assert_eq!(canvas.px(3, 1), [80, 0, 255]);
        // Rows 10..40 and 50..80, columns 10,50 and 40,80: the two middle values of the
        // twelve are 40 and 50.
        assert_eq!(canvas.px(5, 0), [45, 0, 255]);
        assert_eq!(canvas.px(0, 2), [45, 0, 255]);
    }

    #[test]
    fn charspot_boxes_come_back_in_crop_pixels() {
        let crop = Rgb::new(300, 600);
        let (canvas, (fx, fy)) = charspot_canvas(&crop);
        assert_eq!(canvas.width % CHARSPOT_CELL, 0);
        assert_eq!(canvas.height % CHARSPOT_CELL, 0);
        assert!(canvas.width / CHARSPOT_CELL * (canvas.height / CHARSPOT_CELL) <= CHARSPOT_BUDGET);
        // The crop keeps its shape and lies inside the canvas: a canvas pixel is the
        // same number of crop pixels both ways, within the rounding of the scaled size.
        assert!((fx / fy - 1.0).abs() < 0.02, "{fx} {fy}");
        assert!(300.0 / fx <= canvas.width as f32 + 0.5);
        assert!(600.0 / fy <= canvas.height as f32 + 0.5);
    }

    #[test]
    fn nar_patches_are_laid_out_row_by_row_and_padded() {
        let crop = Rgb::new(140, 70);
        let input = nar_input(&crop);
        let (rows, cols) = input.grid;
        assert!(
            rows * cols <= NAR_BUDGET && cols == 2 * rows,
            "{rows}x{cols}"
        );
        let n = rows * cols;
        assert_eq!(input.valid[..n], vec![1.0; n][..]);
        assert!(input.valid[n..].iter().all(|v| *v == 0.0));
        assert_eq!((input.rows[cols], input.cols[cols]), (1, 0));
        assert_eq!(
            (input.rows[cols - 1], input.cols[cols - 1]),
            (0, cols as i32 - 1)
        );
        // A black pixel, normalised, red first.
        assert!((input.patches[0] - (0.0 - NAR_MEAN[0]) / NAR_STD[0]).abs() < 1e-6);
        assert!(
            (input.patches[2 * NAR_PATCH * NAR_PATCH] - (0.0 - NAR_MEAN[2]) / NAR_STD[2]).abs()
                < 1e-6
        );
        assert!(input.patches[n * 588..].iter().all(|v| *v == 0.0));
    }

    // --- charspot's decode ---------------------------------------------------

    fn maps<'a>(
        heat: &'a [f32],
        boxes: &'a [f32],
        ruby: &'a [f32],
        h: usize,
        w: usize,
    ) -> DenseMaps<'a> {
        DenseMaps {
            heat,
            boxes,
            ruby,
            height: h,
            width: w,
        }
    }
    // 2 x 3 cells; centres at +0.5 cell, sizes exp(0) * 8 = 8 px
    const H: [f32; 6] = [0.9, 0.1, 0.0, 0.0, 0.5, 0.31];
    fn bx() -> Vec<f32> {
        [vec![0.5; 6], vec![0.5; 6], vec![0.0; 6], vec![0.0; 6]].concat()
    }

    #[test]
    fn three_centres_three_characters() {
        let b = bx();
        let d = charspot_detect(&maps(&H, &b, &[0.0; 6], 2, 3), 2, 3).unwrap();
        assert_eq!(
            d.boxes,
            vec![
                [0.0, 0.0, 8.0, 8.0],
                [8.0, 8.0, 16.0, 16.0],
                [16.0, 8.0, 24.0, 16.0]
            ]
        );
        assert_eq!(d.scores, vec![0.9, 0.5, 0.31]);
        assert_eq!(
            d.geo,
            vec![
                [0.5, 0.5, 1.0, 1.0],
                [1.5, 1.5, 1.0, 1.0],
                [2.5, 1.5, 1.0, 1.0]
            ]
        );
    }

    #[test]
    fn furigana_is_dropped() {
        let b = bx();
        let mut ruby = [0.0f32; 6];
        ruby[4] = 0.6;
        let d = charspot_detect(&maps(&H, &b, &ruby, 2, 3), 2, 3).unwrap();
        assert_eq!(d.boxes, vec![[0.0, 0.0, 8.0, 8.0], [16.0, 8.0, 24.0, 16.0]]);
    }

    #[test]
    fn nothing_above_the_threshold_is_no_characters() {
        let b = bx();
        assert!(charspot_detect(&maps(&[0.3; 6], &b, &[0.0; 6], 2, 3), 2, 3).is_none());
        assert!(charspot_detect(&maps(&H, &b, &[0.5; 6], 2, 3), 2, 3).is_none());
    }

    #[test]
    fn overlap_and_centre_rules() {
        assert_eq!(
            charspot_nms(
                &[
                    [0.0, 0.0, 10.0, 10.0],
                    [1.0, 1.0, 11.0, 11.0],
                    [30.0, 0.0, 40.0, 10.0]
                ],
                &[0.9, 0.8, 0.7]
            ),
            vec![0, 2]
        );
        assert_eq!(
            charspot_nms(
                &[[12.0, 12.0, 14.0, 14.0], [0.0, 0.0, 20.0, 20.0]],
                &[0.8, 0.9]
            ),
            vec![1]
        );
    }

    #[test]
    fn equal_scores_keep_the_first() {
        assert_eq!(
            charspot_nms(
                &[[0.0, 0.0, 10.0, 10.0], [1.0, 1.0, 11.0, 11.0]],
                &[0.5, 0.5]
            ),
            vec![0]
        );
    }

    /// NMS is the reference's (kept verbatim here) on boxes with infinite, NaN and huge
    /// coordinates, where two boxes apart in x can still meet with a NaN IoU (`0 * inf`)
    /// and suppress, and on plain ones.
    #[test]
    fn nms_is_the_reference_on_infinite_and_huge_boxes() {
        fn reference(boxes: &[[f32; 4]], scores: &[f32]) -> Vec<usize> {
            let mut order: Vec<usize> = (0..boxes.len().min(scores.len())).collect();
            order.sort_by(|&a, &b| {
                let (x, y) = (-scores[a], -scores[b]);
                match (x.is_nan(), y.is_nan()) {
                    (false, false) => x.partial_cmp(&y).unwrap().then(a.cmp(&b)),
                    (a_nan, b_nan) if a_nan != b_nan => a_nan.cmp(&b_nan),
                    _ => a.cmp(&b),
                }
            });
            let area = |b: &[f32; 4]| clip_low(b[2] - b[0], 0.0) * clip_low(b[3] - b[1], 0.0);
            let suppresses = |a: &[f32; 4], b: &[f32; 4]| {
                let inter = clip_low(np_min(a[2], b[2]) - np_max(a[0], b[0]), 0.0)
                    * clip_low(np_min(a[3], b[3]) - np_max(a[1], b[1]), 0.0);
                let iou = inter / (area(a) + area(b) - inter + 1e-6);
                let (acx, acy) = ((a[0] + a[2]) / 2.0, (a[1] + a[3]) / 2.0);
                let (bcx, bcy) = ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0);
                let (hx, hy) = ((a[2] - a[0]) * 0.25, (a[3] - a[1]) * 0.25);
                let inside = (bcx - acx).abs() <= hx && (bcy - acy).abs() <= hy;
                iou >= CHARSPOT_NMS_IOU || iou.is_nan() || inside
            };
            let mut alive = vec![true; order.len()];
            let mut keep = Vec::new();
            for i in 0..order.len() {
                if !alive[i] {
                    continue;
                }
                let kept = &boxes[order[i]];
                keep.push(order[i]);
                for (j, live) in alive.iter_mut().enumerate().skip(i + 1) {
                    if *live && suppresses(kept, &boxes[order[j]]) {
                        *live = false;
                    }
                }
            }
            keep
        }
        let inf = f32::INFINITY;
        // Apart in x, unbounded in y: the reference suppresses the second.
        let tall = [[0.0, -inf, 1.0, inf], [5.0, -inf, 6.0, inf]];
        assert_eq!(reference(&tall, &[0.9, 0.8]), [0]);
        assert_eq!(charspot_nms(&tall, &[0.9, 0.8]), [0]);
        // Apart in x, finite but overflowing in y.
        let huge = [[0.0, -3e38, 1.0, 3e38], [5.0, -3e38, 6.0, 3e38]];
        assert_eq!(
            charspot_nms(&huge, &[0.9, 0.8]),
            reference(&huge, &[0.9, 0.8])
        );
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..3000 {
            let n = (next() % 8) as usize;
            let mut boxes = Vec::with_capacity(n);
            let mut scores = Vec::with_capacity(n);
            for _ in 0..n {
                let coord = |r: u64| match r % 12 {
                    0 => inf,
                    1 => -inf,
                    2 => f32::NAN,
                    3 => 3e38,
                    4 => -3e38,
                    _ => ((r >> 8) % 64) as f32,
                };
                let (x0, y0) = (coord(next()), coord(next()));
                let (w, h) = ((next() % 20) as f32, (next() % 20) as f32);
                boxes.push(if next() % 3 == 0 {
                    [x0, y0, coord(next()), coord(next())]
                } else {
                    [x0, y0, x0 + w, y0 + h]
                });
                scores.push(match next() % 10 {
                    0 => f32::NAN,
                    _ => (next() % 100) as f32 / 100.0,
                });
            }
            assert_eq!(
                charspot_nms(&boxes, &scores),
                reference(&boxes, &scores),
                "{boxes:?} {scores:?}"
            );
        }
    }

    /// Cases just inside and outside the fast-path coordinate bound (`2^30`), reversed
    /// corners, touching/equal zero-area boxes, and ordinary bounded sets all match
    /// the reference NMS.
    #[test]
    fn nms_fast_bound_reversed_and_zero_area_match_reference() {
        fn reference(boxes: &[[f32; 4]], scores: &[f32]) -> Vec<usize> {
            let mut order: Vec<usize> = (0..boxes.len().min(scores.len())).collect();
            order.sort_by(|&a, &b| {
                let (x, y) = (-scores[a], -scores[b]);
                match (x.is_nan(), y.is_nan()) {
                    (false, false) => x.partial_cmp(&y).unwrap().then(a.cmp(&b)),
                    (a_nan, b_nan) if a_nan != b_nan => a_nan.cmp(&b_nan),
                    _ => a.cmp(&b),
                }
            });
            let area = |b: &[f32; 4]| clip_low(b[2] - b[0], 0.0) * clip_low(b[3] - b[1], 0.0);
            let suppresses = |a: &[f32; 4], b: &[f32; 4]| {
                let inter = clip_low(np_min(a[2], b[2]) - np_max(a[0], b[0]), 0.0)
                    * clip_low(np_min(a[3], b[3]) - np_max(a[1], b[1]), 0.0);
                let iou = inter / (area(a) + area(b) - inter + 1e-6);
                let (acx, acy) = ((a[0] + a[2]) / 2.0, (a[1] + a[3]) / 2.0);
                let (bcx, bcy) = ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0);
                let (hx, hy) = ((a[2] - a[0]) * 0.25, (a[3] - a[1]) * 0.25);
                let inside = (bcx - acx).abs() <= hx && (bcy - acy).abs() <= hy;
                iou >= CHARSPOT_NMS_IOU || iou.is_nan() || inside
            };
            let mut alive = vec![true; order.len()];
            let mut keep = Vec::new();
            for i in 0..order.len() {
                if !alive[i] {
                    continue;
                }
                let kept = &boxes[order[i]];
                keep.push(order[i]);
                for (j, live) in alive.iter_mut().enumerate().skip(i + 1) {
                    if *live && suppresses(kept, &boxes[order[j]]) {
                        *live = false;
                    }
                }
            }
            keep
        }

        let bound = (1u32 << 30) as f32;
        let just_over = bound.next_up();
        let cases = [
            (
                "at fast bound apart in x",
                vec![
                    [-bound, -bound, 0.0, bound],
                    [0.0, -bound, bound, bound],
                    [bound, -bound, bound, bound],
                ],
                vec![0.9, 0.8, 0.7],
            ),
            (
                "just outside fast bound",
                vec![
                    [-just_over, -bound, 0.0, bound],
                    [0.0, -bound, just_over, bound],
                ],
                vec![0.9, 0.8],
            ),
            (
                "reversed corners",
                vec![
                    [10.0, 10.0, 2.0, 2.0],
                    [5.0, 5.0, 15.0, 15.0],
                    [10.0, 10.0, 2.0, 2.0],
                    [0.0, 0.0, 20.0, 20.0],
                ],
                vec![0.9, 0.8, 0.7, 0.6],
            ),
            (
                "equal and touching zero-area boxes",
                vec![
                    [5.0, 5.0, 5.0, 5.0],
                    [5.0, 5.0, 5.0, 5.0],
                    [5.0, 5.0, 6.0, 6.0],
                    [5.0, 10.0, 5.0, 10.0],
                ],
                vec![0.9, 0.8, 0.7, 0.6],
            ),
            (
                "extra unused box outside bound",
                vec![
                    [0.0, 0.0, 10.0, 10.0],
                    [20.0, 0.0, 30.0, 10.0],
                    [f32::NAN; 4],
                ],
                vec![0.9, 0.8],
            ),
        ];
        for (name, boxes, scores) in &cases {
            assert_eq!(
                charspot_nms(boxes, scores),
                reference(boxes, scores),
                "{name}"
            );
        }

        // Random bounded batches including reversed corners, touching edges, zero-area
        // boxes and NaN scores.
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..3000 {
            let n = (next() % 12) as usize;
            let mut boxes = Vec::with_capacity(n);
            let mut scores = Vec::with_capacity(n);
            for _ in 0..n {
                let coord = |r: u64| match r % 10 {
                    0 => bound,
                    1 => -bound,
                    2 => -0.0,
                    3 => 0.0,
                    _ => ((r >> 8) % 128) as f32 - 32.0,
                };
                let (x0, y0) = (coord(next()), coord(next()));
                let (w, h) = ((next() % 24) as f32, (next() % 24) as f32);
                boxes.push(match next() % 4 {
                    0 => [x0, y0, coord(next()), coord(next())],
                    1 => [x0, y0, x0, y0],
                    _ => [x0, y0, x0 + w, y0 + h],
                });
                scores.push(match next() % 10 {
                    0 => f32::NAN,
                    _ => (next() % 100) as f32 / 100.0,
                });
            }
            assert_eq!(
                charspot_nms(&boxes, &scores),
                reference(&boxes, &scores),
                "{boxes:?} {scores:?}"
            );
        }
    }

    /// The chain on strided rows is the reference's (kept verbatim here) on inputs
    /// with NaN, -inf and ties, where a skip-the-NaN walk picked another successor.
    #[test]
    fn the_strided_chain_is_the_reference_with_nan_and_ties() {
        fn reference(pair: &[f32], start: &[f32], end: &[f32]) -> Vec<usize> {
            let n = start.len();
            if n == 0 {
                return Vec::new();
            }
            let mut used = vec![false; n];
            let mut cur = argmax(start.iter().copied());
            let mut seq = Vec::with_capacity(n);
            seq.push(cur);
            used[cur] = true;
            while seq.len() < n {
                let row = &pair[cur * n..(cur + 1) * n];
                let next = |k: usize| if used[k] { f32::NEG_INFINITY } else { row[k] };
                let mut j = argmax((0..n).map(next));
                if end[cur] > next(j) {
                    let rest: Vec<usize> = (0..n).filter(|&k| !used[k]).collect();
                    j = rest[argmax(rest.iter().map(|&k| start[k]))];
                }
                seq.push(j);
                used[j] = true;
                cur = j;
            }
            seq
        }
        // A NaN successor wins at its index (numpy argmax), not the largest number.
        let pair = [0.0, 0.9, f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let (start, end) = ([1.0, 0.0, 0.0], [0.0; 3]);
        assert_eq!(charspot_chain_strided(&pair, 3, &start, &end), [0, 2, 1]);
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut pick = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            match seed % 9 {
                0 => f32::NAN,
                1 => f32::NEG_INFINITY,
                2 => 0.5,
                _ => (seed >> 40) as f32 / (1u64 << 24) as f32,
            }
        };
        for n in 1..9usize {
            for _ in 0..200 {
                let stride = n + 3;
                let mut strided = vec![0.0f32; n * stride];
                let mut dense = vec![0.0f32; n * n];
                for r in 0..n {
                    for c in 0..n {
                        let v = pick();
                        strided[r * stride + c] = v;
                        dense[r * n + c] = v;
                    }
                }
                let start: Vec<f32> = (0..n).map(|_| pick()).collect();
                let end: Vec<f32> = (0..n).map(|_| pick()).collect();
                assert_eq!(
                    charspot_chain_strided(&strided, stride, &start, &end),
                    reference(&dense, &start, &end),
                    "n={n}"
                );
            }
        }
    }

    #[test]
    fn the_chain_follows_the_best_successor() {
        let pair = [0.0, 0.0, 0.5, 0.7, 0.0, 0.3, 0.1, 0.2, 0.0];
        assert_eq!(
            charspot_chain(&pair, &[0.1, 0.9, 0.2], &[0.0, 0.0, 0.0]),
            vec![1, 0, 2]
        );
        assert_eq!(
            charspot_chain(&pair, &[0.1, 0.9, 0.2], &[0.0, 0.8, 0.0]),
            vec![1, 2, 0]
        );
    }

    #[test]
    fn an_end_tie_continues_the_chain() {
        let pair = [0.0, 0.0, 0.5, 0.7, 0.0, 0.3, 0.1, 0.2, 0.0];
        assert_eq!(
            charspot_chain(&pair, &[0.1, 0.9, 0.2], &[0.0, 0.7, 0.0]),
            vec![1, 0, 2]
        );
    }

    #[test]
    fn the_class_table() {
        let t = charspot_classes(vec!["a".into(), "b".into()]).unwrap();
        assert_eq!(t.len(), 6830);
        assert_eq!(
            (
                &t[0][..],
                &t[2][..],
                &t[6818][..],
                &t[6821][..],
                &t[6822][..],
                &t[6829][..]
            ),
            ("a", "", "!!", "??", "!!!", "???")
        );
        assert!(charspot_classes(vec![String::new(); 6819]).is_err());
    }

    // --- charspot's canvas batches and tail parts --------------------------------

    #[test]
    fn canvases_follow_the_ladder() {
        assert_eq!(charspot_canvas_size(32, 48), (32, 48));
        assert_eq!(charspot_canvas_size(80, 16), (96, 16));
    }

    #[test]
    fn a_cheap_merge_is_made() {
        // apart 1024 + 6 and 1024 + 9, merged 1024 + 18: a gain of 1021
        assert_eq!(
            canvas_batches(&[(32, 48), (48, 48)], 64),
            vec![(vec![0, 1], (48, 48))]
        );
    }

    #[test]
    fn a_merge_that_costs_more_is_not_made() {
        // apart 1024 + 256 and 1024 + 256; merged onto 4096 x 4096: 1024 + 2 * 65536
        assert_eq!(
            canvas_batches(&[(16, 4096), (4096, 16)], 64),
            vec![(vec![0], (16, 4096)), (vec![1], (4096, 16))]
        );
    }

    #[test]
    fn batches_stop_at_64() {
        let b = canvas_batches(&vec![(32, 32); 70], 64);
        assert_eq!(b.iter().map(|(i, _)| i.len()).collect::<Vec<_>>(), [64, 6]);
        assert_eq!(b[1].0[0], 64);
    }

    #[test]
    fn tail_parts_skip_empty_rows() {
        assert_eq!(
            tail_parts(&[3, 10, 0, 5], 1 << 18, 512),
            vec![vec![1, 3, 0]]
        );
        assert_eq!(
            tail_parts(&[3, 10, 0, 5], 250, 512),
            vec![vec![1, 3], vec![0]]
        );
        assert!(tail_parts(&[0, 0], 1 << 18, 512).is_empty());
    }

    #[test]
    fn a_long_row_still_gets_a_part() {
        // 600² = 360,000 > 2^18: the first row is taken anyway, alone
        assert_eq!(tail_parts(&[3, 600], 1 << 18, 512), vec![vec![1], vec![0]]);
        assert_eq!(tail_parts(&[513], 1 << 18, 512), vec![vec![0]]);
        // 362² * 2 = 262,088 <= 2^18 still pairs; 363² * 2 = 263,538 does not
        assert_eq!(tail_parts(&[362, 362], 1 << 18, 512), vec![vec![0, 1]]);
        assert_eq!(
            tail_parts(&[363, 363], 1 << 18, 512),
            vec![vec![0], vec![1]]
        );
        // the row cap alone: 513 one-character rows make 512 + 1
        let p = tail_parts(&vec![1; 513], 1 << 18, 512);
        assert_eq!(p.iter().map(Vec::len).collect::<Vec<_>>(), [512, 1]);
    }

    #[test]
    fn a_tail_part_is_at_least_two_wide() {
        assert_eq!(charspot_tail_width(1), 2);
        assert_eq!(charspot_tail_width(2), 2);
        assert_eq!(charspot_tail_width(600), 600);
    }

    #[test]
    fn a_small_gpu_caps_the_canvas_batch() {
        assert_eq!(charspot_batch_cap(None), 64);
        assert_eq!(charspot_batch_cap(Some(8)), 8);
        assert_eq!(charspot_batch_cap(Some(128)), 64);
        assert_eq!(charspot_batch_cap(Some(0)), 1);
    }

    #[test]
    fn characters_come_back_in_chain_order_in_crop_pixels() {
        let det = Detected {
            boxes: vec![[0.0, 0.0, 8.0, 8.0], [8.0, 0.0, 16.0, 8.0]],
            scores: vec![0.9, 0.8],
            geo: vec![[0.0; 4]; 2],
        };
        let classes: Vec<String> = ["x", "y", "z"].map(String::from).to_vec();
        let (text, chars) = charspot_chars(&[1, 0], &[2, 0], &det, &classes, (0.5, 2.0));
        assert_eq!(text, "xz");
        assert_eq!(chars[0], ("x".to_string(), [4.0, 0.0, 8.0, 16.0], 0.8));
        // an id outside the class table writes nothing
        let (text, chars) = charspot_chars(&[0, 1], &[7000, 1], &det, &classes, (1.0, 1.0));
        assert_eq!(text, "y");
        assert_eq!(chars[0].0, "");
    }

    #[test]
    fn a_canvas_size_without_drawing_it() {
        for (h, w) in [
            (1, 1),
            (10, 300),
            (300, 10),
            (64, 64),
            (17, 5),
            (1000, 37),
            (37, 1000),
            (4000, 4000),
        ] {
            let crop = Rgb {
                width: w,
                height: h,
                data: vec![128; w * h * 3],
            };
            let (c, _) = charspot_canvas(&crop);
            assert_eq!(charspot_canvas_hw(h, w), (c.height, c.width), "{h} x {w}");
        }
    }

    #[test]
    fn a_dense_batch_is_zero_padded_and_at_least_two_cells_a_side() {
        let px = |w: usize, h: usize, seed: usize| Rgb {
            width: w,
            height: h,
            data: (0..w * h * 3)
                .map(|i| ((i + seed) % 251 + 1) as u8)
                .collect(),
        };
        let (a, b) = (px(16, 16, 0), px(32, 16, 7));
        let d = charspot_dense_input(&[&a, &b], (16, 32));
        // the graph's smallest side is 2 cells: 16 px becomes 32
        assert_eq!((d.len, d.height, d.width), (2, 32, 32));
        assert_eq!(d.hw, vec![16, 16, 16, 32]);
        assert_eq!(d.img.len(), 2 * 3 * 32 * 32);
        let at = |r: usize, c: usize, y: usize, x: usize| d.img[((r * 3 + c) * 32 + y) * 32 + x];
        // planar, the bytes as they are
        assert_eq!(at(0, 0, 0, 0), f32::from(a.data[0]));
        assert_eq!(at(0, 2, 3, 5), f32::from(a.data[(3 * 16 + 5) * 3 + 2]));
        assert_eq!(at(1, 1, 15, 31), f32::from(b.data[(15 * 32 + 31) * 3 + 1]));
        // padding is zero
        assert_eq!(at(0, 0, 0, 16), 0.0);
        assert_eq!(at(0, 1, 16, 0), 0.0);
        assert_eq!(at(1, 2, 16, 31), 0.0);
    }

    #[test]
    fn a_rows_maps_are_its_own_slice_of_the_batch() {
        // 2 rows, heat + 4 box + ruby channels, 1 x 2 cells
        let v: Vec<f32> = (0..2 * 6 * 2).map(|i| i as f32).collect();
        let m = charspot_batch_maps(&v, 1, 1, 2);
        assert_eq!((m.height, m.width), (1, 2));
        assert_eq!(m.heat, &[12.0, 13.0]);
        assert_eq!(m.boxes, &[14.0, 15.0, 16.0, 17.0, 18.0, 19.0, 20.0, 21.0]);
        assert_eq!(m.ruby, &[22.0, 23.0]);
    }

    fn row(n: usize) -> Detected {
        Detected {
            boxes: (0..n)
                .map(|k| [8.0 * k as f32, 0.0, 8.0 * k as f32 + 8.0, 8.0])
                .collect(),
            scores: (0..n).map(|k| 0.9 - 0.1 * k as f32).collect(),
            geo: vec![[0.5; 4]; n],
        }
    }

    #[test]
    fn tail_input_pads_with_geo_one_and_mask_false() {
        let one = row(1);
        let t = charspot_tail_input(&[&one]);
        assert_eq!((t.rows, t.width), (1, 2));
        assert_eq!(t.boxes, [0.0, 0.0, 8.0, 8.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(t.geo, [0.5, 0.5, 0.5, 0.5, 1.0, 1.0, 1.0, 1.0]);
        assert_eq!(t.mask, [true, false]);
        let three = row(3);
        let t = charspot_tail_input(&[&three, &one]);
        assert_eq!((t.rows, t.width), (2, 3));
        assert_eq!(t.boxes.len(), 2 * 3 * 4);
        assert_eq!(&t.boxes[12..16], &[0.0, 0.0, 8.0, 8.0]);
        assert_eq!(t.mask, [true, true, true, true, false, false]);
    }

    #[test]
    fn a_crop_over_the_tail_graphs_characters_reads_elsewhere() {
        // 1024 characters still fit (alone: 2 * 1024² > 2^18); 1025 do not
        let (parts, over) = charspot_tail_plan(&[3, 1025, 0, 1024]);
        assert_eq!(parts, vec![vec![3], vec![0]]);
        assert_eq!(over, vec![1]);
        let (parts, over) = charspot_tail_plan(&[0, 0]);
        assert!(parts.is_empty() && over.is_empty());
    }

    #[test]
    fn each_row_of_a_part_chains_its_own_characters() {
        // a part of two rows, 3 characters wide: row a has 3, row b has 1 (padded)
        let (a, b) = (row(3), row(1));
        let classes: Vec<String> = ["x", "y", "z"].map(String::from).to_vec();
        let nan = f32::NAN;
        let ids = [2, 1, 0, 1, 99, 99];
        #[rustfmt::skip]
        let pair = [
            0.0, 0.1, 0.5,  0.0, 0.0, 0.0,  0.0, 0.6, 0.0, // row a
            0.0, nan, nan,  nan, nan, nan,  nan, nan, nan, // row b: only [0][0] is its own
        ];
        let start = [0.9, 0.1, 0.2, 0.3, nan, nan];
        let end = [0.0, 0.0, 0.0, 0.0, nan, nan];
        let r = charspot_part_chars(
            &[&a, &b],
            3,
            &ids,
            &pair,
            &start,
            &end,
            &classes,
            &[(1.0, 1.0), (2.0, 2.0)],
        );
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].0, "zxy");
        assert_eq!(r[1].0, "y");
        assert_eq!(r[1].1, vec![("y".to_string(), [0.0, 0.0, 16.0, 16.0], 0.9)]);
    }

    /// The Rust decode against the authors' `core.py` on real maps (TEXTBOX-GPU.md §20.2):
    /// for every row of `MOKURO_CHARSPOT_DUMPS` (`tools/textbox_export/charspot_dump.py`'s
    /// JSON lines; the gate uses at least 1,000 crops), [`charspot_detect`] on the crop's
    /// maps gives the dump's boxes, scores and geometry bit for bit, in the same order
    /// (or nothing where the dump has `"detected": null`), and [`charspot_chain`] on the
    /// dump's tail scores gives its sequence. The dump must be written with exp in f64
    /// (`"exp": "f64"`, the script's default): numpy's own f32 exp differs from it in the
    /// last bits. Each number is an f32 written exactly, so parsing it as f64 and casting
    /// gives the same bits. The variable is this test's own:
    /// `MOKURO_CHARSPOT_DUMPS=<file> cargo test -p bunko-vlm --release --lib -- --ignored --exact textbox::tests::charspot_decode_parity`.
    #[test]
    #[ignore = "needs charspot_dump.py's output (MOKURO_CHARSPOT_DUMPS)"]
    fn charspot_decode_parity() {
        use std::io::BufRead;

        let path = std::env::var_os("MOKURO_CHARSPOT_DUMPS")
            .unwrap_or_else(|| panic!("MOKURO_CHARSPOT_DUMPS is not set"));
        let file = std::fs::File::open(&path)
            .unwrap_or_else(|e| panic!("{}: {e}", Path::new(&path).display()));
        fn f32s(v: &serde_json::Value) -> Vec<f32> {
            v.as_array()
                .unwrap_or_else(|| panic!("not an array: {v}"))
                .iter()
                .map(|x| x.as_f64().unwrap_or_else(|| panic!("not a number: {x}")) as f32)
                .collect()
        }
        fn quads(v: &serde_json::Value) -> Vec<[f32; 4]> {
            v.as_array()
                .unwrap_or_else(|| panic!("not an array: {v}"))
                .iter()
                .map(|q| <[f32; 4]>::try_from(f32s(q)).expect("four numbers"))
                .collect()
        }
        // Bit for bit: NaN equals NaN with the same bits, and -0.0 differs from 0.0.
        fn bits(v: &[f32]) -> Vec<u32> {
            v.iter().map(|x| x.to_bits()).collect()
        }
        fn quad_bits(v: &[[f32; 4]]) -> Vec<[u32; 4]> {
            v.iter().map(|q| q.map(f32::to_bits)).collect()
        }

        let (mut crops, mut found, mut chars) = (0usize, 0usize, 0usize);
        let mut differ = Vec::new();
        for line in std::io::BufReader::new(file).lines() {
            let line = line.unwrap();
            if line.trim().is_empty() {
                continue;
            }
            let row: serde_json::Value = serde_json::from_str(&line).unwrap();
            let name = row["file"].as_str().unwrap_or("?").to_string();
            assert_eq!(
                row["exp"].as_str(),
                Some("f64"),
                "{name}: a dump written with numpy's own exp (--numpy-exp) cannot match bit for \
                 bit; write it again without --numpy-exp"
            );
            crops += 1;
            let dim =
                |k: &str| row[k].as_u64().unwrap_or_else(|| panic!("{name}: no {k}")) as usize;
            let (h8, w8) = (dim("height"), dim("width"));
            let (heat, boxes, ruby) = (f32s(&row["heat"]), f32s(&row["box"]), f32s(&row["ruby"]));
            assert_eq!(
                (heat.len(), boxes.len(), ruby.len()),
                (h8 * w8, 4 * h8 * w8, h8 * w8),
                "{name}: map sizes"
            );
            let maps = DenseMaps {
                heat: &heat,
                boxes: &boxes,
                ruby: &ruby,
                height: h8,
                width: w8,
            };
            let got = charspot_detect(&maps, h8, w8);
            let want = &row["detected"];
            let det = match (got, want.is_null()) {
                (None, true) => continue,
                (Some(g), true) => {
                    differ.push(format!(
                        "{name}: {} characters, the authors' detect keeps none",
                        g.boxes.len()
                    ));
                    continue;
                }
                (None, false) => {
                    differ.push(format!(
                        "{name}: no characters, the authors' detect keeps some"
                    ));
                    continue;
                }
                (Some(g), false) => g,
            };
            found += 1;
            let (wb, ws, wg) = (
                quads(&want["boxes"]),
                f32s(&want["scores"]),
                quads(&want["geo"]),
            );
            if det.boxes.len() != wb.len() {
                differ.push(format!(
                    "{name}: {} characters kept, the authors' detect keeps {}",
                    det.boxes.len(),
                    wb.len()
                ));
                continue;
            }
            chars += wb.len();
            let (gb, gs, gg) = (
                quad_bits(&det.boxes),
                bits(&det.scores),
                quad_bits(&det.geo),
            );
            let (eb, es, eg) = (quad_bits(&wb), bits(&ws), quad_bits(&wg));
            if let Some(k) =
                (0..wb.len()).find(|&k| gb[k] != eb[k] || gs[k] != es[k] || gg[k] != eg[k])
            {
                differ.push(format!(
                    "{name}: character {k} differs: box {:?} / {:?}, score {:?} / {:?}, geo {:?} / {:?}",
                    det.boxes[k], wb[k], det.scores[k], ws[k], det.geo[k], wg[k]
                ));
            }
            let n = wb.len();
            let (pair, start, end) = (f32s(&row["pair"]), f32s(&row["start"]), f32s(&row["end"]));
            assert_eq!(
                (pair.len(), start.len(), end.len()),
                (n * n, n, n),
                "{name}: tail score sizes"
            );
            let seq: Vec<usize> = row["seq"]
                .as_array()
                .unwrap_or_else(|| panic!("{name}: no seq"))
                .iter()
                .map(|k| k.as_u64().expect("an index") as usize)
                .collect();
            let chain = charspot_chain(&pair, &start, &end);
            if chain != seq {
                differ.push(format!("{name}: chain {chain:?}, the authors' {seq:?}"));
            }
        }
        eprintln!(
            "charspot decode: {crops} crops ({found} with characters, {chars} characters), {} differ",
            differ.len()
        );
        assert!(crops > 0, "no rows in {}", Path::new(&path).display());
        assert!(
            differ.is_empty(),
            "{} of {crops} crops differ: {differ:#?}",
            differ.len()
        );
    }
}
