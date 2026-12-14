//! `cv2.findContours(bitmap, RETR_LIST, CHAIN_APPROX_SIMPLE)` (spec B.2): Suzuki–Abe
//! border following on 8-connected foreground, returning outer borders **and**
//! hole borders, as polygons of border-pixel coordinates where the chain changes
//! direction.
//!
//! The image is treated as surrounded by background (OpenCV pads it), so
//! foreground touching the edge is traced like any other. Contours come out in the
//! reverse of their discovery (raster) order, which is the order OpenCV's list
//! mode yields; the order only matters for the 3000-candidate cap and for the tile
//! merge order.

/// One contour: integer `(x, y)` vertices.
pub type Contour = Vec<[i32; 2]>;

/// 8-neighbourhood, counter-clockwise on screen starting east: `(dy, dx)`.
const DIRS: [(isize, isize); 8] = [
    (0, 1),
    (-1, 1),
    (-1, 0),
    (-1, -1),
    (0, -1),
    (1, -1),
    (1, 0),
    (1, 1),
];

/// Borders of the non-zero pixels of a `width × height` mask.
#[cfg_attr(not(test), allow(dead_code))]
pub fn find_contours(mask: &[bool], width: usize, height: usize) -> Vec<Contour> {
    let pw = width + 2;
    let ph = height + 2;
    let mut f = vec![0i8; pw * ph];
    for y in 0..height {
        let src = &mask[y * width..(y + 1) * width];
        let dst = &mut f[(y + 1) * pw + 1..(y + 1) * pw + 1 + width];
        for (d, &m) in dst.iter_mut().zip(src) {
            if m {
                *d = 1;
            }
        }
    }
    find_contours_grid(&mut f, width, height)
}

/// Borders of pixels with `prob > thresh` in a row-major `width × height` probability
/// map whose rows are `stride` elements apart (avoids allocating a separate `Vec<bool>`).
pub(crate) fn find_contours_from_prob(
    prob: &[f32],
    stride: usize,
    width: usize,
    height: usize,
    thresh: f32,
) -> Vec<Contour> {
    let pw = width + 2;
    let ph = height + 2;
    let mut f = vec![0i8; pw * ph];
    for y in 0..height {
        let src = &prob[y * stride..y * stride + width];
        let dst = &mut f[(y + 1) * pw + 1..(y + 1) * pw + 1 + width];
        for (d, &v) in dst.iter_mut().zip(src) {
            *d = i8::from(v > thresh);
        }
    }
    find_contours_grid(&mut f, width, height)
}

/// Suzuki–Abe RETR_LIST over a padded `(width + 2) × (height + 2)` grid of `i8`
/// states: `0` background, `1` unvisited foreground, `2` visited non-east-zero border,
/// `-1` visited east-zero border. Since RETR_LIST never uses border IDs (only `== 0`,
/// `== 1`, `>= 1`, `!= 0`), 4 states suffice and cut grid memory 4×.
fn find_contours_grid(f: &mut [i8], width: usize, height: usize) -> Vec<Contour> {
    let pw = width + 2;
    let pw_i = pw as isize;
    let offsets: [isize; 8] = [
        1,
        -pw_i + 1,
        -pw_i,
        -pw_i - 1,
        -1,
        pw_i - 1,
        pw_i,
        pw_i + 1,
    ];
    let mut contours: Vec<Contour> = Vec::new();
    for i in 1..=height {
        let row_base = i * pw;
        let mut j = 1usize;
        while j <= width {
            // Fast-skip 8 background bytes at a time (90%+ of DBNet maps are 0).
            while j + 8 <= width + 1 {
                let idx = row_base + j;
                let word = u64::from_ne_bytes([
                    f[idx] as u8,
                    f[idx + 1] as u8,
                    f[idx + 2] as u8,
                    f[idx + 3] as u8,
                    f[idx + 4] as u8,
                    f[idx + 5] as u8,
                    f[idx + 6] as u8,
                    f[idx + 7] as u8,
                ]);
                if word == 0 {
                    j += 8;
                } else {
                    break;
                }
            }
            if j > width {
                break;
            }
            let idx = row_base + j;
            let v = f[idx];
            if v == 0 {
                j += 1;
                continue;
            }
            let d0 = if v == 1 && f[idx - 1] == 0 {
                4usize // west background -> outer border
            } else if v >= 1 && f[idx + 1] == 0 {
                0usize // east background -> hole border
            } else {
                j += 1;
                continue;
            };
            contours.push(trace(f, pw, &offsets, (i as isize, j as isize), idx, d0));
            j += 1;
        }
    }
    contours.reverse();
    contours
}

/// Steps 3.1–3.5 of Suzuki–Abe from `start` with initial background direction `d0`;
/// returns the CHAIN_APPROX_SIMPLE polygon in unpadded coordinates directly.
fn trace(
    f: &mut [i8],
    _pw: usize,
    offsets: &[isize; 8],
    start: (isize, isize),
    start_idx: usize,
    d0: usize,
) -> Contour {
    let (i, j) = start;
    // 3.1: clockwise from `from` (direction `d0`) for a non-zero neighbour.
    let mut found = None;
    for k in 0..8 {
        let d = (d0 + 8 - k) & 7;
        let n_idx = (start_idx as isize + offsets[d]) as usize;
        if f[n_idx] != 0 {
            found = Some((n_idx, d));
            break;
        }
    }
    let Some((p1_idx, d_to_p1)) = found else {
        f[start_idx] = -1;
        return vec![[(j - 1) as i32, (i - 1) as i32]];
    };
    let mut out: Contour = Vec::with_capacity(16);
    out.push([(j - 1) as i32, (i - 1) as i32]);
    let mut p3 = start;
    let mut p3_idx = start_idx;
    // Direction from p3 to p2 (initially p2 = p1, so direction from start to p1 is d_to_p1).
    let mut dprev = d_to_p1;
    let mut first_dir = 0usize;
    let mut prev_dir = 0usize;
    let mut step_count = 0usize;
    loop {
        // 3.3: counter-clockwise from the element after p2.
        let mut east_zero = false;
        let mut cur_dir = 0usize;
        let mut p4_idx = p3_idx;
        for k in 1..=8 {
            let d = (dprev + k) & 7;
            let q_idx = (p3_idx as isize + offsets[d]) as usize;
            if f[q_idx] != 0 {
                cur_dir = d;
                p4_idx = q_idx;
                break;
            }
            if d == 0 {
                east_zero = true;
            }
        }
        // CHAIN_APPROX_SIMPLE on the fly: record vertices where chain direction changes.
        if step_count == 0 {
            first_dir = cur_dir;
        } else if cur_dir != prev_dir {
            out.push([(p3.1 - 1) as i32, (p3.0 - 1) as i32]);
        }
        prev_dir = cur_dir;
        step_count += 1;
        // 3.4
        if east_zero {
            f[p3_idx] = -1;
        } else if f[p3_idx] == 1 {
            f[p3_idx] = 2;
        }
        // 3.5
        if p4_idx == start_idx && p3_idx == p1_idx {
            // Check whether start (out[0]) is collinear with incoming last step & outgoing first step.
            if step_count > 2 && prev_dir == first_dir && out.len() > 1 {
                out.remove(0);
            }
            break;
        }
        let (dy, dx) = DIRS[cur_dir];
        p3 = (p3.0 + dy, p3.1 + dx);
        p3_idx = p4_idx;
        // New p2 is old p3; direction from new p3 to new p2 is the reverse of cur_dir.
        dprev = (cur_dir + 4) & 7;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mask(rows: &[&str]) -> (Vec<bool>, usize, usize) {
        let h = rows.len();
        let w = rows[0].len();
        let m = rows
            .iter()
            .flat_map(|r| r.chars().map(|c| c == '#'))
            .collect();
        (m, w, h)
    }

    #[test]
    fn block_at_origin() {
        let (m, w, h) = mask(&["#####.", "#####.", "#####.", "#####.", "......"]);
        let c = find_contours(&m, w, h);
        assert_eq!(c.len(), 1);
        let mut v = c[0].clone();
        v.sort();
        assert_eq!(v, vec![[0, 0], [0, 3], [4, 0], [4, 3]]);
    }

    #[test]
    fn ring_has_hole_border() {
        let (m, w, h) = mask(&["#####", "#...#", "#...#", "#####"]);
        let c = find_contours(&m, w, h);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn single_pixel() {
        let (m, w, h) = mask(&["...", ".#.", "..."]);
        assert_eq!(find_contours(&m, w, h), vec![vec![[1, 1]]]);
    }
}
