//! Differential tests: [`super::write_str`] and [`super::write_float`] /
//! [`super::float_repr`] against their a8150c0f versions (`old_*`), on generated strings
//! and on f64 bit patterns.

use super::*;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn scale() -> usize {
    std::env::var("BUNKO_DIFF_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

/// `float_repr` at a8150c0f.
fn old_float_repr(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    let sci = format!("{f:e}");
    let (sign, rest) = match sci.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", sci.as_str()),
    };
    let (mantissa, exp) = rest.split_once('e').unwrap_or((rest, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let decpt = exp + 1;
    let mut out = String::from(sign);
    if decpt > -4 && decpt <= 16 {
        if decpt <= 0 {
            out.push_str("0.");
            out.extend(std::iter::repeat_n('0', (-decpt) as usize));
            out.push_str(&digits);
        } else if decpt as usize >= digits.len() {
            out.push_str(&digits);
            out.extend(std::iter::repeat_n('0', decpt as usize - digits.len()));
            out.push_str(".0");
        } else {
            out.push_str(&digits[..decpt as usize]);
            out.push('.');
            out.push_str(&digits[decpt as usize..]);
        }
    } else {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let e = decpt - 1;
        let _ = write!(out, "e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
    }
    out
}

/// `write_str` at a8150c0f.
fn old_write_str(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if ensure_ascii && (c as u32) > 0x7e => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{:04x}", unit);
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn gen_string(rng: &mut Rng) -> String {
    let len = match rng.below(4) {
        0 => 0,
        1 => rng.below(4),
        2 => rng.below(40),
        _ => rng.below(300),
    };
    (0..len)
        .map(|_| match rng.below(10) {
            0 => char::from_u32(rng.below(0x20) as u32).unwrap(),
            1 => *[
                '"',
                '\\',
                '/',
                '\u{7F}',
                '\u{80}',
                '\u{9F}',
                '\u{A0}',
                '\u{2028}',
                '\u{2029}',
                '\u{FEFF}',
                '\u{FFFD}',
                '\u{FFFF}',
                '\u{D7FF}',
                '\u{E000}',
                '\u{10FFFF}',
                '\u{1F600}',
                '\u{10000}',
            ]
            .get(rng.below(17))
            .unwrap(),
            2 => loop {
                if let Some(c) = char::from_u32(rng.below(0x11_0000) as u32) {
                    break c;
                }
            },
            3 => char::from_u32(0x80 + rng.below(0x780) as u32).unwrap(),
            4 => char::from_u32(0x3040 + rng.below(0x100) as u32).unwrap(),
            _ => char::from_u32(0x20 + rng.below(0x5F) as u32).unwrap(),
        })
        .collect()
}

#[test]
fn write_str_matches_the_old_char_loop() {
    let mut rng = Rng(0x0571_21A6 | 1);
    let cases = 1_000_000 * scale();
    let mut bytes = 0usize;
    for case in 0..cases {
        let s = gen_string(&mut rng);
        for ensure_ascii in [true, false] {
            let (mut got, mut want) = (String::from("x"), String::from("x"));
            write_str(&mut got, &s, ensure_ascii);
            old_write_str(&mut want, &s, ensure_ascii);
            assert_eq!(got, want, "case {case}: {s:?} ensure_ascii={ensure_ascii}");
            bytes += got.len();
        }
    }
    eprintln!("write_str: {cases} strings x 2 styles identical ({bytes} bytes)");
}

#[test]
fn float_repr_matches_the_old_layout() {
    let mut rng = Rng(0xF10A7 | 1);
    let cases = 5_000_000 * scale();
    let specials = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        0.1,
        1e16,
        1e15,
        9_999_999_999_999_998.0,
        1e-4,
        1e-5,
        0.0001,
        0.00001,
        f64::MIN_POSITIVE,
        f64::MAX,
        f64::MIN,
        f64::EPSILON,
        5e-324,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        1_790_878_208.5,
        123_456_789_012_345_680.0,
    ];
    for f in specials {
        let mut got = String::new();
        write_float(&mut got, f);
        assert_eq!(got, old_float_repr(f), "{f:?}");
        assert_eq!(float_repr(f), old_float_repr(f), "{f:?}");
    }
    for case in 0..cases {
        let f = match rng.below(4) {
            // Any bit pattern: every exponent, subnormals, NaN payloads.
            0 | 1 => f64::from_bits(rng.next()),
            // Integers as floats, both sides of 1e16.
            2 => {
                (rng.next() % 100_000_000_000_000_000) as f64
                    * if rng.below(2) == 0 { 1.0 } else { -1.0 }
            }
            // Short decimals: Unix times with a fraction, scores.
            _ => (rng.next() % 10_000_000_000) as f64 / 10f64.powi(rng.below(12) as i32),
        };
        let mut got = String::from("[");
        write_float(&mut got, f);
        assert_eq!(
            &got[1..],
            old_float_repr(f),
            "case {case}: {f:?} ({:#x})",
            f.to_bits()
        );
    }
    eprintln!("float_repr: {cases} floats identical");
}
