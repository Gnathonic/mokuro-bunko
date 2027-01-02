//! The volume cover thumbnail `<Volume>.webp` (spec ocr-ppocr-layout §9): the cover
//! page decoded like Pillow's `convert("RGB")`, `ImageOps.contain(img, (250, 350),
//! LANCZOS)` (which also enlarges small covers), saved as lossy WebP, quality 85,
//! method 6, no metadata.
//!
//! Its own crate so the lite server (no ONNX Runtime) can make covers: `bunko-ocr`
//! re-exports everything here.
//!
//! The resampler is a port of Pillow's `ImagingResample` (two separable passes,
//! horizontal first, Lanczos-3 with support scaled for reduction, 22-bit fixed
//! point coefficients), so thumbnails look like the ones 0.5.2 made. The encoder is
//! libwebp (BSD-3-Clause) through the `webp` crate (MIT/Apache-2.0); the `image`
//! crate only writes lossless WebP. Byte-equality with Pillow's file is not a goal
//! (Pillow wraps the same libwebp encoder, but container details differ by version).
//! Covers decode with the `image` crate's decoders plus jxl-rs for JPEG XL ([`jxl`]).
//!
//! Memory: [`make_thumbnail_limited`] refuses images whose decode would allocate more
//! than a caller-given budget (a hostile or broken "cover" cannot blow up a 1 GB
//! host); peak use is the decoded RGB image plus one resampling pass (for JPEG XL,
//! the decoder's 32-bit planes, which [`jxl::check_budget`] counts).

pub mod jxl;

/// What can go wrong making a thumbnail.
#[derive(Debug, thiserror::Error)]
pub enum ThumbError {
    #[error("cannot decode image: {0}")]
    Decode(String),
    #[error("cannot encode image: {0}")]
    Encode(String),
}

pub type Result<T, E = ThumbError> = std::result::Result<T, E>;

/// Default decode budget of [`make_thumbnail`]: 512 MiB of pixel buffers, sides up
/// to 32768 px (a 1700×2800 page needs 14 MiB).
pub const DEFAULT_MAX_ALLOC: u64 = 512 * 1024 * 1024;
pub const DEFAULT_MAX_SIDE: u32 = 32_768;

/// The box the cover is fitted into: `(width, height)`.
pub const THUMBNAIL_BOX: (u32, u32) = (250, 350);
/// WebP quality (0–100).
pub const THUMBNAIL_QUALITY: f32 = 85.0;
/// libwebp effort (0–6).
const THUMBNAIL_METHOD: i32 = 6;

/// `ImageOps.contain`'s output size for a `width × height` image in `bx`.
pub fn contain_size(width: u32, height: u32, bx: (u32, u32)) -> (u32, u32) {
    let im_ratio = width as f64 / height as f64;
    let dest_ratio = bx.0 as f64 / bx.1 as f64;
    let mut size = bx;
    if im_ratio != dest_ratio {
        if im_ratio > dest_ratio {
            let new_h = (height as f64 / width as f64 * bx.0 as f64).round_ties_even() as u32;
            if new_h != bx.1 {
                size = (bx.0, new_h);
            }
        } else {
            let new_w = (width as f64 / height as f64 * bx.1 as f64).round_ties_even() as u32;
            if new_w != bx.0 {
                size = (new_w, bx.1);
            }
        }
    }
    (size.0.max(1), size.1.max(1))
}

const PRECISION_BITS: u32 = 32 - 8 - 2;

fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        return 1.0;
    }
    let x = x * std::f64::consts::PI;
    x.sin() / x
}

fn lanczos(x: f64) -> f64 {
    if (-3.0..3.0).contains(&x) {
        sinc(x) * sinc(x / 3.0)
    } else {
        0.0
    }
}

/// Pillow `precompute_coeffs` + `normalize_coeffs_8bpc`: per output index the first
/// input index, the tap count and the fixed-point weights.
fn coeffs(in_size: usize, out_size: usize) -> (usize, Vec<(usize, usize)>, Vec<i32>) {
    let scale = in_size as f64 / out_size as f64;
    let filterscale = scale.max(1.0);
    let support = 3.0 * filterscale;
    let ksize = support.ceil() as usize * 2 + 1;
    let mut bounds = Vec::with_capacity(out_size);
    let mut kk = vec![0i32; out_size * ksize];
    let mut w = Vec::with_capacity(ksize);
    let ss = 1.0 / filterscale;
    let scale_fp = (1u64 << PRECISION_BITS) as f64;
    for xx in 0..out_size {
        let center = (xx as f64 + 0.5) * scale;
        let xmin = ((center - support + 0.5) as i64).max(0) as usize;
        let xmax = ((center + support + 0.5) as i64).min(in_size as i64) as usize;
        let n = xmax.saturating_sub(xmin);
        w.clear();
        let mut ww = 0.0;
        for x in 0..n {
            let v = lanczos((x as f64 + xmin as f64 - center + 0.5) * ss);
            w.push(v);
            ww += v;
        }
        let krow = &mut kk[xx * ksize..xx * ksize + n];
        for (slot, &v) in krow.iter_mut().zip(&w) {
            let v = if ww != 0.0 { v / ww } else { v };
            let scaled = v * scale_fp;
            *slot = if v < 0.0 {
                (-0.5 + scaled) as i32
            } else {
                (0.5 + scaled) as i32
            };
        }
        bounds.push((xmin, n));
    }
    (ksize, bounds, kk)
}

#[inline]
fn clip8(v: i64) -> u8 {
    if v >= (1i64 << PRECISION_BITS << 8) {
        255
    } else if v <= 0 {
        0
    } else {
        (v >> PRECISION_BITS) as u8
    }
}

/// Pillow's `Image.resize(size, LANCZOS)` for an RGB (or BGR — channels are
/// independent) 8-bit image.
pub fn resize_lanczos_rgb(
    src: &[u8],
    width: usize,
    height: usize,
    out_w: usize,
    out_h: usize,
) -> Vec<u8> {
    if out_w == width && out_h == height {
        return src.to_vec();
    }
    if out_w == 0 || out_h == 0 {
        return Vec::new();
    }
    let need_h = out_w != width;
    let need_v = out_h != height;
    let half: i64 = 1 << (PRECISION_BITS - 1);

    let v_coeffs = need_v.then(|| coeffs(height, out_h));
    // Rows the vertical pass reads.
    let (y_first, y_last) = match &v_coeffs {
        Some((_, bv, _)) => (
            bv.first().map_or(0, |b| b.0),
            bv.last().map_or(0, |b| b.0 + b.1),
        ),
        None => (0, height),
    };

    let tmp_owned: Option<Vec<u8>> = if need_h {
        let (kh, bh, wh) = coeffs(width, out_w);
        let rows = y_last - y_first;
        let mut tmp = vec![0u8; out_w * rows * 3];
        for y in 0..rows {
            let src_row = src[(y + y_first) * width * 3..(y + y_first + 1) * width * 3]
                .as_chunks::<3>()
                .0;
            let dst_row = tmp[y * out_w * 3..(y + 1) * out_w * 3]
                .as_chunks_mut::<3>()
                .0;
            for ((xx, dpx), &(xmin, n)) in dst_row.iter_mut().enumerate().zip(&bh) {
                let k = &wh[xx * kh..xx * kh + n];
                let spx = &src_row[xmin..xmin + n];
                let (mut a0, mut a1, mut a2) = (half, half, half);
                for (&w, p) in k.iter().zip(spx) {
                    let w = i64::from(w);
                    a0 += i64::from(p[0]) * w;
                    a1 += i64::from(p[1]) * w;
                    a2 += i64::from(p[2]) * w;
                }
                dpx[0] = clip8(a0);
                dpx[1] = clip8(a1);
                dpx[2] = clip8(a2);
            }
        }
        Some(tmp)
    } else {
        None
    };

    if !need_v {
        return tmp_owned.unwrap_or_else(|| src.to_vec());
    }
    let (kv, bv, wv) = v_coeffs.expect("need_v implies v_coeffs");
    let (tmp_slice, tmp_w, row0) = match tmp_owned.as_deref() {
        Some(t) => (t, out_w, y_first),
        None => (src, width, 0),
    };
    let row_bytes = tmp_w * 3;
    let mut out = vec![0u8; out_h * row_bytes];
    // Interchanged vertical pass: outer loop over filter taps, inner unit-stride loop
    // into an L1-resident accumulator (identical i64 fixed-point sum, SIMD-friendly).
    let mut acc = vec![0i64; row_bytes];
    for (yy, &(ymin, n)) in bv.iter().enumerate() {
        acc.fill(half);
        let k = &wv[yy * kv..yy * kv + n];
        for (y, &w) in k.iter().enumerate() {
            let w64 = i64::from(w);
            let srow = &tmp_slice[(ymin - row0 + y) * row_bytes..(ymin - row0 + y + 1) * row_bytes];
            for (a, &v) in acc.iter_mut().zip(srow) {
                *a += i64::from(v) * w64;
            }
        }
        let drow = &mut out[yy * row_bytes..(yy + 1) * row_bytes];
        for (d, &a) in drow.iter_mut().zip(&acc) {
            *d = clip8(a);
        }
    }
    out
}

/// Encode the cover thumbnail from a page image's file bytes: returns the WebP bytes.
pub fn make_thumbnail(image_bytes: &[u8]) -> Result<Vec<u8>> {
    make_thumbnail_limited(image_bytes, DEFAULT_MAX_ALLOC, DEFAULT_MAX_SIDE)
}

/// [`make_thumbnail`] with a decode budget: images needing more than `max_alloc`
/// bytes of buffers, or wider/taller than `max_side`, are refused before decoding.
/// A decoder that panics on a broken image fails this cover only.
pub fn make_thumbnail_limited(
    image_bytes: &[u8],
    max_alloc: u64,
    max_side: u32,
) -> Result<Vec<u8>> {
    jxl::register();
    jxl::check_budget(image_bytes, max_alloc).map_err(ThumbError::Decode)?;
    let mut limits = ::image::Limits::default();
    limits.max_alloc = Some(max_alloc);
    limits.max_image_width = Some(max_side);
    limits.max_image_height = Some(max_side);
    let mut reader = ::image::ImageReader::new(std::io::Cursor::new(image_bytes))
        .with_guessed_format()
        .map_err(|e| ThumbError::Decode(e.to_string()))?;
    reader.limits(limits);
    let rgb = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reader.decode()))
        .map_err(|_| ThumbError::Decode("the image decoder panicked".into()))?
        .map_err(|e| ThumbError::Decode(e.to_string()))?
        .into_rgb8();
    let (w, h) = (rgb.width(), rgb.height());
    let (tw, th) = contain_size(w, h, THUMBNAIL_BOX);
    let pixels = resize_lanczos_rgb(
        rgb.as_raw(),
        w as usize,
        h as usize,
        tw as usize,
        th as usize,
    );
    // Free the decoded full-resolution cover (14-50+ MiB) before libwebp allocates its encoder.
    drop(rgb);
    let mut config =
        webp::WebPConfig::new().map_err(|()| ThumbError::Encode("libwebp config".into()))?;
    config.lossless = 0;
    config.quality = THUMBNAIL_QUALITY;
    config.method = THUMBNAIL_METHOD;
    let encoded = webp::Encoder::from_rgb(&pixels, tw, th)
        .encode_advanced(&config)
        .map_err(|e| ThumbError::Encode(format!("libwebp: {e:?}")))?;
    Ok(encoded.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contain_like_pillow() {
        assert_eq!(contain_size(1777, 2800, THUMBNAIL_BOX), (222, 350));
        assert_eq!(contain_size(3850, 2800, THUMBNAIL_BOX), (250, 182));
        assert_eq!(contain_size(100, 140, THUMBNAIL_BOX), (250, 350));
        assert_eq!(contain_size(50, 100, THUMBNAIL_BOX), (175, 350));
    }

    #[test]
    fn constant_image_stays_constant() {
        let src = vec![200u8; 40 * 30 * 3];
        let out = resize_lanczos_rgb(&src, 40, 30, 17, 23);
        assert!(out.iter().all(|&v| v == 200));
        let up = resize_lanczos_rgb(&src, 40, 30, 90, 70);
        assert!(up.iter().all(|&v| v == 200));
    }
    /// The JPEG XL page fixture of `bunko-ocr` (24×16, lossless).
    fn jxl_page() -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../bunko-ocr/tests/fixtures/jxl/page-rgb.jxl");
        std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    /// Regression: a volume of JPEG XL pages got no cover; its first page would not
    /// decode.
    #[test]
    fn thumbnail_of_a_jxl_page() {
        let webp = make_thumbnail(&jxl_page()).expect("thumbnail");
        assert_eq!(&webp[0..4], b"RIFF");
        let back = ::image::load_from_memory(&webp).expect("decode");
        assert_eq!(
            (back.width(), back.height()),
            contain_size(24, 16, THUMBNAIL_BOX)
        );
    }

    #[test]
    fn a_jxl_cover_over_the_budget_is_refused() {
        assert!(matches!(
            make_thumbnail_limited(&jxl_page(), DEFAULT_MAX_ALLOC, 20),
            Err(ThumbError::Decode(_))
        ));
        assert!(matches!(
            make_thumbnail_limited(&jxl_page(), 100, DEFAULT_MAX_SIDE),
            Err(ThumbError::Decode(_))
        ));
        assert!(make_thumbnail_limited(&jxl_page(), 1024 * 1024, 24).is_ok());
    }

    /// Regression (security review): the `image` crate's budget only sees the output
    /// buffers (24×16 RGB, twice 1152 bytes), but jxl-rs decodes into 32-bit planes
    /// (4608 bytes). A JPEG XL cover whose planes would not fit is refused even though
    /// its output would.
    #[test]
    fn a_jxl_cover_whose_decoder_planes_exceed_the_budget_is_refused() {
        assert!(matches!(
            make_thumbnail_limited(&jxl_page(), 3000, DEFAULT_MAX_SIDE),
            Err(ThumbError::Decode(_))
        ));
        let planes = 24 * 16 * 3 * 4;
        assert!(make_thumbnail_limited(&jxl_page(), planes + 4, DEFAULT_MAX_SIDE).is_ok());
    }
}

#[cfg(test)]
mod pillow_golden {
    use base64::Engine;

    use super::*;

    #[test]
    fn lanczos_and_contain_match_pillow() {
        // The fixture lives with bunko-ocr's other Pillow goldens (gen_pillow_golden.py).
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../bunko-ocr/tests/golden/pillow_golden.json"
        );
        let f: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("json");
        let b64 = |v: &serde_json::Value| {
            base64::engine::general_purpose::STANDARD
                .decode(v.as_str().expect("b64"))
                .expect("b64")
        };
        let n = |v: &serde_json::Value| v.as_u64().expect("int") as usize;
        for c in f["lanczos"].as_array().expect("cases") {
            let out = resize_lanczos_rgb(
                &b64(&c["src"]),
                n(&c["w"]),
                n(&c["h"]),
                n(&c["W"]),
                n(&c["H"]),
            );
            assert_eq!(
                out,
                b64(&c["dst"]),
                "lanczos {}x{} -> {}x{}",
                c["w"],
                c["h"],
                c["W"],
                c["H"]
            );
        }
        for c in f["contain"].as_array().expect("contain") {
            let v: Vec<u32> = c
                .as_array()
                .expect("row")
                .iter()
                .map(|x| x.as_u64().unwrap_or(0) as u32)
                .collect();
            assert_eq!(
                contain_size(v[0], v[1], THUMBNAIL_BOX),
                (v[2], v[3]),
                "contain {}x{}",
                v[0],
                v[1]
            );
        }
    }

    #[test]
    fn thumbnail_is_lossy_webp_of_the_right_size() {
        let mut png = Vec::new();
        let img = ::image::RgbImage::from_fn(500, 700, |x, y| {
            ::image::Rgb([(x % 256) as u8, (y % 256) as u8, 128])
        });
        img.write_to(
            &mut std::io::Cursor::new(&mut png),
            ::image::ImageFormat::Png,
        )
        .expect("png");
        let webp = make_thumbnail(&png).expect("thumbnail");
        assert_eq!(&webp[0..4], b"RIFF");
        assert_eq!(&webp[12..16], b"VP8 ");
        let back = ::image::load_from_memory(&webp).expect("decode");
        assert_eq!((back.width(), back.height()), (250, 350));
    }

    #[test]
    fn a_cover_over_the_budget_is_refused() {
        let mut png = Vec::new();
        ::image::RgbImage::new(2000, 3000)
            .write_to(
                &mut std::io::Cursor::new(&mut png),
                ::image::ImageFormat::Png,
            )
            .expect("png");
        assert!(matches!(
            make_thumbnail_limited(&png, 1024 * 1024, DEFAULT_MAX_SIDE),
            Err(ThumbError::Decode(_))
        ));
        assert!(matches!(
            make_thumbnail_limited(&png, DEFAULT_MAX_ALLOC, 1000),
            Err(ThumbError::Decode(_))
        ));
        assert!(make_thumbnail_limited(&png, 64 * 1024 * 1024, 4000).is_ok());
    }
}
