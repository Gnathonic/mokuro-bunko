//! sha256 of bunko's decoded BGR bytes per image (decoder parity checks).
use sha2::{Digest, Sha256};
fn main() {
    for p in std::env::args().skip(1) {
        let img = bunko_ocr::image::decode_bgr(&std::fs::read(&p).unwrap()).unwrap();
        let h = Sha256::digest(img.as_raw());
        println!(
            "{p} bunko {} {}x{}",
            &format!("{h:x}")[..16],
            img.width(),
            img.height()
        );
    }
}
