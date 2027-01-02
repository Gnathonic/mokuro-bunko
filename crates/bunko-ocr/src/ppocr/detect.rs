//! DBNet post-processing, the dense-page pass policy and tiling (`ppocr.py:504-866`,
//! spec §3.2–§3.6). Everything here is pure; the network runs in [`super::PpOcr`].

use std::sync::OnceLock;

use super::contours::find_contours_from_prob;
use super::fillpoly::{PolyEdge, fill_poly_with_scratch};
use super::geometry::{
    Quad, bounds, convex_intersection_area, order_quad, polygon_area, quad_size, rect_to_quad,
    same_line, unclip_distance, union_quad,
};
use super::minrect::{MinRectScratch, bounding_rect, min_area_rect_with_scratch};
use crate::image::{ImageView, resize_linear_rows};
use crate::py;

pub const DEFAULT_SIDE: u32 = 1120;
pub const SIDE_MULTIPLE: usize = 32;
pub const MAX_UPSCALE: f64 = 1.5;
pub const IMAGENET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
pub const IMAGENET_STD: [f32; 3] = [0.229, 0.224, 0.225];
pub const DB_THRESH: f32 = 0.15;
pub const DB_BOX_THRESH: f64 = 0.25;
pub const DB_UNCLIP_RATIO: f64 = 1.4;
pub const DB_MIN_SIDE: f64 = 3.0;
pub const DB_MAX_CANDIDATES: usize = 3000;
pub const FINE_THICKNESS_PX: f64 = 24.0;
pub const DENSE_LENGTH_RATIO: f64 = 10.0;
pub const FINE_MIN_LINES: usize = 6;
pub const FUSED_THICKNESS_RATIO: f64 = 1.7;
pub const FUSED_MIN_COUNT: usize = 2;
pub const FINE_TARGET_THICKNESS_PX: f64 = 32.0;
pub const MAX_DETECTOR_PIXELS: usize = 2816 * 2048;
pub const TILE_SIZE: f64 = 1536.0;
pub const TILE_OVERLAP: f64 = 256.0;
pub const TILE_EDGE_MARGIN: f64 = 8.0;
pub const STRIP_ASPECT: f64 = 2.5;

/// `(width, height)` the page is resized to: longest side ~`side`, multiples of 32.
pub fn detector_input_size(width: usize, height: usize, side: u32) -> (usize, usize) {
    let scale = (side as f64 / width.max(height) as f64).min(MAX_UPSCALE);
    scaled_size(width, height, scale)
}

/// `_scaled_size`.
pub fn scaled_size(width: usize, height: usize, scale: f64) -> (usize, usize) {
    let m = SIDE_MULTIPLE as f64;
    let w = (py::round_int(width as f64 * scale / m) as usize * SIDE_MULTIPLE).max(SIDE_MULTIPLE);
    let h = (py::round_int(height as f64 * scale / m) as usize * SIDE_MULTIPLE).max(SIDE_MULTIPLE);
    (w, h)
}

fn imagenet_luts() -> &'static [[f32; 256]; 3] {
    static LUTS: OnceLock<[[f32; 256]; 3]> = OnceLock::new();
    LUTS.get_or_init(|| {
        let mut t = [[0.0f32; 256]; 3];
        for (c, row) in t.iter_mut().enumerate() {
            for (v, slot) in row.iter_mut().enumerate() {
                *slot = (v as f32 / 255.0 - IMAGENET_MEAN[c]) / IMAGENET_STD[c];
            }
        }
        t
    })
}

/// Resize + ImageNet-normalise (BGR order, RGB-named constants) into `[3, H, W]`.
/// Streams resized rows directly into the CHW tensor via 256-entry LUTs without
/// allocating an intermediate full-size `BgrImage`.
pub fn detector_tensor(bgr: ImageView<'_>, size: (usize, usize)) -> Vec<f32> {
    let (w, h) = size;
    let plane = w * h;
    let mut x = vec![0.0f32; 3 * plane];
    let luts = imagenet_luts();
    let (p0, rest) = x.split_at_mut(plane);
    let (p1, p2) = rest.split_at_mut(plane);
    resize_linear_rows(bgr, w, h, |dy, row| {
        let base = dy * w;
        let d0 = &mut p0[base..base + w];
        let d1 = &mut p1[base..base + w];
        let d2 = &mut p2[base..base + w];
        for (i, px) in row.as_chunks::<3>().0.iter().enumerate() {
            d0[i] = luts[0][px[0] as usize];
            d1[i] = luts[1][px[1] as usize];
            d2[i] = luts[2][px[2] as usize];
        }
    });
    x
}

/// A probability map in detector pixels.
#[cfg_attr(not(test), allow(dead_code))]
pub struct ProbMap<'a> {
    pub width: usize,
    pub height: usize,
    pub data: &'a [f32],
}

/// The thresholds of a DBNet post-process: each detector has its own.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DbParams {
    /// A map pixel is text above this probability.
    pub thresh: f32,
    /// A box is kept from this mean probability up.
    pub box_thresh: f64,
    /// How far a box grows back from the shrunk kernel the network draws.
    pub unclip_ratio: f64,
    /// Boxes thinner than this (map pixels) are dropped.
    pub min_side: f64,
    pub max_candidates: usize,
}

/// PP-OCRv6 manga's (`ppocr.py`).
pub const PPOCR_DB: DbParams = DbParams {
    thresh: DB_THRESH,
    box_thresh: DB_BOX_THRESH,
    unclip_ratio: DB_UNCLIP_RATIO,
    min_side: DB_MIN_SIDE,
    max_candidates: DB_MAX_CANDIDATES,
};

/// DBNet map → `[(ordered quad, score)]` in map pixels, with PP-OCR's thresholds.
#[cfg_attr(not(test), allow(dead_code))]
pub fn db_postprocess(prob: &ProbMap<'_>) -> Vec<(Quad, f64)> {
    db_postprocess_with(prob, &PPOCR_DB)
}

/// DBNet map → `[(ordered quad, score)]` in map pixels.
#[cfg_attr(not(test), allow(dead_code))]
pub fn db_postprocess_with(prob: &ProbMap<'_>, p: &DbParams) -> Vec<(Quad, f64)> {
    db_postprocess_strided(prob.data, prob.width, prob.width, prob.height, p)
}

/// DBNet map (row stride `stride`) → `[(ordered quad, score)]` in map pixels.
pub(crate) fn db_postprocess_strided(
    data: &[f32],
    stride: usize,
    width: usize,
    height: usize,
    p: &DbParams,
) -> Vec<(Quad, f64)> {
    let contours = find_contours_from_prob(data, stride, width, height, p.thresh);
    let mut out = Vec::new();
    let mut rect_scratch = MinRectScratch::default();
    let mut mask_buf: Vec<u8> = Vec::new();
    let mut shifted_buf: Vec<[i32; 2]> = Vec::new();
    let mut edges_buf: Vec<PolyEdge> = Vec::new();
    let min_area_bound = p.min_side * p.min_side;
    for contour in contours.iter().take(p.max_candidates) {
        if contour.len() <= 2 {
            // A 1- or 2-point contour has `min_area_rect` height 0 < min_side (when min_side > 0).
            if p.min_side > 0.0 {
                continue;
            }
        }
        let bbox = bounding_rect(contour);
        // Any rotated bounding box of `contour` has area <= AABB area `(bw - 1) * (bh - 1)`.
        // If `w * h < min_side^2`, then `min(w, h) < min_side` is guaranteed.
        if p.min_side > 0.0 {
            let span_w = (bbox.2 - 1).max(0) as f64;
            let span_h = (bbox.3 - 1).max(0) as f64;
            if span_w * span_h < min_area_bound {
                continue;
            }
        }
        let r = min_area_rect_with_scratch(contour, &mut rect_scratch);
        let (w, h) = (r.w as f64, r.h as f64);
        if w.min(h) < p.min_side {
            continue;
        }
        let score = contour_score(
            data,
            stride,
            contour,
            bbox,
            &mut mask_buf,
            &mut shifted_buf,
            &mut edges_buf,
        );
        if score < p.box_thresh {
            continue;
        }
        let grow = 2.0 * unclip_distance(w, h, p.unclip_ratio);
        let (w, h) = (w + grow, h + grow);
        if w.min(h) < p.min_side + 2.0 {
            continue;
        }
        out.push((
            order_quad(&rect_to_quad(
                r.cx as f64,
                r.cy as f64,
                w,
                h,
                r.angle as f64,
            )),
            score,
        ));
    }
    out
}

/// Mean probability inside the filled contour polygon (`cv2.mean` with mask).
fn contour_score(
    data: &[f32],
    stride: usize,
    contour: &[[i32; 2]],
    (x0, y0, bw, bh): (i32, i32, i32, i32),
    mask_buf: &mut Vec<u8>,
    shifted_buf: &mut Vec<[i32; 2]>,
    edges_buf: &mut Vec<PolyEdge>,
) -> f64 {
    let (bw, bh) = (bw as usize, bh as usize);
    let len = bw * bh;
    mask_buf.clear();
    mask_buf.resize(len, 0);
    shifted_buf.clear();
    shifted_buf.extend(contour.iter().map(|p| [p[0] - x0, p[1] - y0]));
    fill_poly_with_scratch(mask_buf, bw, bh, shifted_buf, edges_buf);
    let mut sum = 0.0f64;
    let mut n = 0usize;
    let x0u = x0 as usize;
    let y0u = y0 as usize;
    for y in 0..bh {
        let prob_row = &data[(y0u + y) * stride + x0u..(y0u + y) * stride + x0u + bw];
        let mask_row = &mask_buf[y * bw..(y + 1) * bw];
        for (&m, &p) in mask_row.iter().zip(prob_row) {
            if m != 0 {
                sum += p as f64;
                n += 1;
            }
        }
    }
    if n == 0 { 0.0 } else { sum / n as f64 }
}

/// Median thickness of a page's long lines (the upper median), if enough.
pub fn dense_median(thick: &[f64], lengths: &[f64]) -> Option<f64> {
    let mut body: Vec<f64> = thick
        .iter()
        .zip(lengths)
        .filter(|(t, l)| **l >= DENSE_LENGTH_RATIO * **t)
        .map(|(t, _)| *t)
        .collect();
    if body.len() < FINE_MIN_LINES {
        return None;
    }
    body.sort_by(f64::total_cmp);
    Some(body[body.len() / 2])
}

/// Why a first pass calls for a finer one, or `None`.
pub fn needs_fine_pass(thick: &[f64], lengths: &[f64]) -> Option<String> {
    let median = dense_median(thick, lengths)?;
    if median < FINE_THICKNESS_PX {
        return Some(format!(
            "median column thickness {median:.1}px < {FINE_THICKNESS_PX:.0}px"
        ));
    }
    let fused = thick
        .iter()
        .zip(lengths)
        .filter(|(t, l)| {
            **l >= DENSE_LENGTH_RATIO * median && **t >= FUSED_THICKNESS_RATIO * median
        })
        .count();
    if fused >= FUSED_MIN_COUNT {
        return Some(format!(
            "{fused} boxes >= {FUSED_THICKNESS_RATIO}x median thickness {median:.1}px"
        ));
    }
    None
}

/// Page → detector scale of the fine pass.
pub fn fine_scale(median: f64, first_scale: f64) -> f64 {
    if median <= 0.0 {
        1.0
    } else {
        (first_scale * FINE_TARGET_THICKNESS_PX / median).min(1.0)
    }
}

/// Overlapping `(x0, y0, x1, y1)` tiles, row-major.
pub fn tile_grid(
    width: usize,
    height: usize,
    tile: usize,
    overlap: usize,
) -> Vec<(usize, usize, usize, usize)> {
    let starts = |extent: usize| -> Vec<usize> {
        if extent <= tile {
            return vec![0];
        }
        let count = ((extent - overlap) as f64 / (tile - overlap) as f64).ceil() as usize;
        let step = (extent - tile) as f64 / (count - 1) as f64;
        (0..count)
            .map(|i| py::round_int(i as f64 * step) as usize)
            .collect()
    };
    let mut out = Vec::new();
    for y in starts(height) {
        for x in starts(width) {
            out.push((x, y, (x + tile).min(width), (y + tile).min(height)));
        }
    }
    out
}

/// A box the tile border cut in a way its neighbour tile repairs.
pub fn clipped_by_tile(
    q: &Quad,
    tile: (usize, usize, usize, usize),
    page: (usize, usize),
    overlap: f64,
    margin: f64,
) -> bool {
    let (x0, y0, x1, y1) = (tile.0 as f64, tile.1 as f64, tile.2 as f64, tile.3 as f64);
    let (w, h) = (page.0 as f64, page.1 as f64);
    let (lo_x, lo_y, hi_x, hi_y) = bounds(q);
    let (reach_x, reach_y) = (hi_x - lo_x, hi_y - lo_y);
    (x0 > 0.0 && lo_x <= x0 + margin && reach_x < overlap / 2.0)
        || (x1 < w && hi_x >= x1 - margin && reach_x < overlap / 2.0)
        || (y0 > 0.0 && lo_y <= y0 + margin && reach_y < overlap / 2.0)
        || (y1 < h && hi_y >= y1 - margin && reach_y < overlap / 2.0)
}

/// Merge per-tile detections into page lines (union-find over different tiles).
pub fn merge_tile_lines(quads: &[Quad], scores: &[f64], tiles: &[usize]) -> Vec<(Quad, f64)> {
    let n = quads.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let bb: Vec<(f64, f64, f64, f64)> = quads.iter().map(bounds).collect();
    for i in 0..n {
        for j in i + 1..n {
            if tiles[i] == tiles[j] {
                continue;
            }
            let (bi, bj) = (bb[i], bb[j]);
            if bi.2 < bj.0 || bj.2 < bi.0 || bi.3 < bj.1 || bj.3 < bi.1 {
                continue;
            }
            if find(&mut parent, i) != find(&mut parent, j) && same_line(&quads[i], &quads[j]) {
                let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                parent[rj] = ri;
            }
        }
    }
    // Groups in order of first member (dict insertion order of roots).
    let mut order: Vec<usize> = Vec::new();
    let mut groups: std::collections::HashMap<usize, Vec<usize>> = std::collections::HashMap::new();
    for i in 0..n {
        let r = find(&mut parent, i);
        groups
            .entry(r)
            .or_insert_with(|| {
                order.push(r);
                Vec::new()
            })
            .push(i);
    }
    let mut merged: Vec<(Quad, f64, Vec<usize>)> = Vec::new();
    for r in order {
        let members = &groups[&r];
        let mut seen: Vec<usize> = members.iter().map(|&m| tiles[m]).collect();
        seen.sort_unstable();
        seen.dedup();
        if members.len() == 1 {
            merged.push((quads[members[0]], scores[members[0]], seen));
        } else {
            let lengths: Vec<f64> = members
                .iter()
                .map(|&m| {
                    let (w, h) = quad_size(&quads[m]);
                    w.max(h)
                })
                .collect();
            let ss: Vec<f64> = members.iter().map(|&m| scores[m]).collect();
            let score = py::np_average(&ss, &lengths);
            let qs: Vec<Quad> = members.iter().map(|&m| quads[m]).collect();
            merged.push((union_quad(&qs), score, seen));
        }
    }
    drop_fragments(merged)
        .into_iter()
        .map(|(q, s, _)| (q, s))
        .collect()
}

/// Remove boxes that lie inside a line another tile saw whole.
fn drop_fragments(lines: Vec<(Quad, f64, Vec<usize>)>) -> Vec<(Quad, f64, Vec<usize>)> {
    const INSIDE: f64 = 0.6;
    let areas: Vec<f64> = lines.iter().map(|l| polygon_area(&l.0)).collect();
    let bboxes: Vec<(f64, f64, f64, f64)> = lines.iter().map(|l| bounds(&l.0)).collect();
    let subset = |a: &[usize], b: &[usize]| a.iter().all(|x| b.contains(x));
    let mut keep = Vec::new();
    for i in 0..lines.len() {
        let mut fragment = false;
        let bi = bboxes[i];
        for j in 0..lines.len() {
            if i == j || areas[j] <= areas[i] || areas[i] <= 0.0 || subset(&lines[j].2, &lines[i].2)
            {
                continue;
            }
            let bj = bboxes[j];
            if bi.2 <= bj.0 || bj.2 <= bi.0 || bi.3 <= bj.1 || bj.3 <= bi.1 {
                continue;
            }
            let shared = convex_intersection_area(&lines[i].0, &lines[j].0);
            if shared / areas[i] >= INSIDE {
                fragment = true;
                break;
            }
        }
        if !fragment {
            keep.push(i);
        }
    }
    let mut lines: Vec<Option<(Quad, f64, Vec<usize>)>> = lines.into_iter().map(Some).collect();
    keep.into_iter().filter_map(|i| lines[i].take()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(detector_input_size(1777, 2800, 1120), (704, 1120));
        assert_eq!(detector_input_size(100, 50, 1120), (160, 64));
        assert_eq!(
            tile_grid(1000, 3000, 1536, 256),
            vec![
                (0, 0, 1000, 1536),
                (0, 732, 1000, 2268),
                (0, 1464, 1000, 3000)
            ]
        );
        assert_eq!(
            dense_median(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], &[100.0; 6]),
            Some(4.0)
        );
    }

    #[test]
    fn postprocess_finds_a_box() {
        let (w, h) = (40, 20);
        let mut data = vec![0.0f32; w * h];
        for y in 5..12 {
            for x in 4..30 {
                data[y * w + x] = 0.9;
            }
        }
        let found = db_postprocess(&ProbMap {
            width: w,
            height: h,
            data: &data,
        });
        assert_eq!(found.len(), 1);
        let (q, s) = found[0];
        assert!((s - 0.9).abs() < 1e-6);
        let (qw, qh) = quad_size(&q);
        assert!(qw > 26.0 && qh > 7.0);
    }
}
