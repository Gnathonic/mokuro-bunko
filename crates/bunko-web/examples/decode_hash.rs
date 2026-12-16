//! sha256 of bunko's decoded BGR bytes per image (decoder parity checks).
use sha2::{Digest, Sha256};
fn main() {
    for p in std::env::args().skip(1) {
        let img = bunko_ocr::image::decode_bgr(&std::fs::read(&p).unwrap()).unwrap();
        // sha2 0.11's digest has no LowerHex: the first 8 bytes, as hex
        let h: String = Sha256::digest(img.as_raw())[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        println!("{p} bunko {h} {}x{}", img.width(), img.height());
    }
}
