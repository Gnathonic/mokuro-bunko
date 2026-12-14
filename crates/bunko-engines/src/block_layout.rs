//! Recover line boxes from the whitespace between rows or columns of printed
//! Japanese. NAR and Paddle supply only the ordered text. Never insert or remove a glyph.
use bunko_vlm::{LineRead, Rgb};

/// Preserve the whole block if the ink gives no clear line boundaries.
pub(crate) fn lines(text: String, crop: &Rgb) -> Vec<LineRead> {
    if text.is_empty() {
        return Vec::new();
    }
    if let Some(lines) = split(crop, &text) {
        return lines;
    }
    vec![LineRead {
        text,
        bbox: [0.0, 0.0, crop.width as f32, crop.height as f32],
        vertical: crop.height >= crop.width,
        confs: Vec::new(),
    }]
}

#[derive(Debug)]
struct Band {
    start: usize,
    end: usize,
    first: usize,
    last: usize,
}

fn bands(crop: &Rgb, vertical: bool, pitch: f32) -> Vec<Band> {
    let (width, height) = if vertical {
        (crop.width, crop.height)
    } else {
        (crop.height, crop.width)
    };
    let mut counts = vec![0; width];
    let mut extent = vec![(height, 0); width];
    for (i, px) in crop.data.as_chunks::<3>().0.iter().enumerate() {
        // Green approximates luminance on monochrome manga. Ignore sparse noise below.
        if px[1] >= 145 {
            continue;
        }
        let (x, y) = (i % crop.width, i / crop.width);
        let (across, along) = if vertical { (x, y) } else { (y, x) };
        counts[across] += 1usize;
        extent[across].0 = extent[across].0.min(along);
        extent[across].1 = extent[across].1.max(along + 1);
    }
    let mut out: Vec<Band> = vec![];
    for (i, count) in counts.into_iter().enumerate() {
        if count <= height / 100 {
            continue;
        }
        let (first, last) = extent[i];
        if let Some(prev) = out.last_mut()
            && ((i - prev.end) as f32) < pitch * 0.10
        {
            prev.end = i + 1;
            prev.first = prev.first.min(first);
            prev.last = prev.last.max(last);
        } else {
            out.push(Band {
                start: i,
                end: i + 1,
                first,
                last,
            });
        }
    }
    if vertical {
        out.reverse();
    }
    out
}

fn candidate(crop: &Rgb, vertical: bool, n: usize) -> Option<(f32, Vec<(Band, usize)>)> {
    let estimate = ((crop.width * crop.height) as f32 / n as f32).sqrt();
    let rows = bands(crop, vertical, estimate);
    if rows.len() < 2 || rows.len() * 2 > n {
        return None;
    }
    let total: usize = rows.iter().map(|b| b.last - b.first).sum();
    let pitch = total as f32 / n as f32;
    if pitch < 6.0 {
        return None;
    }
    let gutter = rows
        .windows(2)
        .map(|ab| {
            if vertical {
                ab[0].start - ab[1].end
            } else {
                ab[1].start - ab[0].end
            }
        })
        .min()? as f32
        / pitch;
    // Inter-character gaps in upright columns can look like short horizontal
    // rows. Require wider gutters and longer runs for that interpretation.
    if !vertical && (gutter < 0.2 || n < rows.len() * 3) {
        return None;
    }
    let mut cost = 0.0;
    let mut cells = 0;
    let mut lines = Vec::new();
    for row in rows {
        let thickness = (row.end - row.start) as f32 / pitch;
        let length = (row.last - row.first) as f32 / pitch;
        if !(0.50..=1.35).contains(&thickness) || length < 0.5 {
            return None;
        }
        let count = length.round() as usize;
        // Penalize widths far from a square glyph and fractional cell counts.
        cost += (thickness - 0.9).abs() + (length - count as f32).abs();
        cells += count;
        lines.push((row, count));
    }
    let score = cost / lines.len() as f32;
    (cells == n && score < if gutter > 0.3 { 0.48 } else { 0.38 }).then_some((score, lines))
}

fn split(crop: &Rgb, text: &str) -> Option<Vec<LineRead>> {
    let n = text.chars().count();
    if n < 3 || crop.width < 10 || crop.height < 10 {
        return None;
    }
    let (vertical, lines) = match (candidate(crop, true, n), candidate(crop, false, n)) {
        (Some((a, _)), Some((b, _))) if (a - b).abs() < 0.1 => return None,
        (Some((a, v)), Some((b, _))) if a < b => (true, v),
        (_, Some((_, h))) => (false, h),
        (Some((_, v)), None) => (true, v),
        _ => return None,
    };
    let mut chars = text.chars();
    Some(
        lines
            .into_iter()
            .map(|(b, count)| {
                let bbox = if vertical {
                    [b.start, b.first, b.end, b.last]
                } else {
                    [b.first, b.start, b.last, b.end]
                };
                LineRead {
                    text: chars.by_ref().take(count).collect(),
                    bbox: bbox.map(|x| x as f32),
                    vertical,
                    confs: vec![],
                }
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {

    use super::*;

    fn fixture(vertical: bool) -> Rgb {
        let mut image = Rgb::new(100, 100);
        image.data.fill(255);
        for (offset, len) in [(10, 60), (45, 80)] {
            for i in offset..offset + 18 {
                for j in 8..8 + len {
                    let (x, y) = if vertical { (i, j) } else { (j, i) };
                    let at = 3 * (y * image.width + x);
                    image.data[at..at + 3].fill(0);
                }
            }
        }
        image
    }

    #[test]
    fn columns_run_right_to_left_and_rows_top_to_bottom() {
        let text = "あいうえおかき";
        for vertical in [true, false] {
            let lines = super::lines(text.into(), &fixture(vertical));
            assert_eq!(lines.len(), 2);
            assert!(lines.iter().all(|l| l.vertical == vertical));
            assert_eq!(
                lines.iter().map(|l| l.text.as_str()).collect::<String>(),
                text
            );
            if vertical {
                assert_eq!(lines[0].text, "あいうえ");
                assert_eq!(lines[0].bbox, [45., 8., 63., 88.]);
            } else {
                assert_eq!(lines[0].text, "あいう");
                assert_eq!(lines[1].bbox, [8., 45., 88., 63.]);
            }
        }
    }

    #[test]
    fn ambiguous_or_blank_crops_keep_the_original_reading() {
        let crop = Rgb::new(40, 80);
        let lines = super::lines("あいうえお".into(), &crop);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].bbox, [0., 0., 40., 80.]);
        assert_eq!(lines[0].text, "あいうえお");
        assert!(super::lines(String::new(), &crop).is_empty());
        assert!(split(&fixture(true), "短い").is_none());
    }
}
