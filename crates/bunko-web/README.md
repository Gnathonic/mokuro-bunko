# bunko-web

bunko's `ppocr-manga` page reader and line layout, compiled to WebAssembly for the
reader's in-browser OCR. The browser runs the two models with onnxruntime-web;
everything between them is `bunko-ocr` and `bunko-layout` code:

- `build.rs` generates the reader from `bunko-ocr/src/ppocr/{mod,reader}.rs` with
  the model calls made `async` (and nothing else changed). An edit that stops
  applying after a bunko change fails the build.
- The recognizer callback returns reduced CTC steps (`cls`, `conf`, `blank` per
  timestep), not `[n, T, classes]` probabilities. The models stay the pinned
  upstream files (`bunko-ocr/src/models.rs`); the browser chains
  `assets/ctc-steps.onnx` (452 bytes: first `ArgMax`, `ReduceMax` and the class-0
  slice, made by `tools/make_ctc_steps.py`) after the recognizer, keeping the
  probabilities on the GPU under WebGPU.

## Build

One command builds the package Mokuro Reader vendors, `dist/bunko-web-<version>.tar.gz`
(`crates/xtask/src/web_pack.rs`):

```sh
rustup target add wasm32-unknown-unknown
rustup component add rust-src
cargo xtask web-pack --out dist
```

It runs exactly this build, the one `SOURCE.json` records (`build`):

```sh
RUSTC_BOOTSTRAP=1 RUSTFLAGS="-Ctarget-feature=-reference-types,-multivalue \
  --remap-path-prefix=$WORKSPACE=/bunko --remap-path-prefix=$CARGO_HOME=/cargo \
  --remap-path-prefix=$SYSROOT=/rust --remap-path-prefix=$TARGET_DIR=/target \
  --remap-path-prefix=$BUILD_DIR=/build" \
  cargo build -Zbuild-std=std,panic_abort --locked -p bunko-web --profile web --target wasm32-unknown-unknown
```

and then `wasm-bindgen --target web` on `$TARGET_DIR/wasm32-unknown-unknown/web/bunko_web.wasm`.

- **Why std is rebuilt without reference types.** Since Rust 1.82 the wasm32 target
  turns on reference types and multi-value by default, and the prebuilt std comes
  compiled with them. wasm-bindgen then keeps JavaScript values in an externref
  table, and WebKit on iOS crashes in those table writes. `-Zbuild-std` (unstable,
  so `RUSTC_BOOTSTRAP=1` on the stable toolchain, plus the `rust-src` component)
  compiles std with the same flags as the crate. `web-pack` refuses a wasm whose
  `target_features` name either feature or that has an externref table, and so does
  `web-pack --check`.
- **The wasm-bindgen CLI** must be the version of the `wasm-bindgen` crate (pinned with
  `=` in `Cargo.toml`, resolved in `Cargo.lock`). `web-pack` reads it from
  `Cargo.lock` and, when `target/wasm-bindgen-cli-<version>/` does not have it yet,
  runs `cargo install wasm-bindgen-cli --locked --version =<version>` into it; another
  CLI (`--wasm-bindgen <path>`) must report the same version.
- **Why the paths are remapped.** The wasm keeps source paths for panic locations:
  of the checkout, of cargo's registry, of std (compiled from the toolchain's
  `rust-src`) and of the files `build.rs` generates in the build folder. Each is
  mapped to a fixed name: `$WORKSPACE` the checkout, `$CARGO_HOME` cargo's home,
  `$SYSROOT` `rustc --print sysroot`, `$TARGET_DIR` and `$BUILD_DIR` `cargo metadata`'s
  `target_directory` and `build_directory` (the same folder unless build-dir is set);
  rustc takes the last matching flag, so the folders inside others come last.
  `web-pack` fails when one of this machine's folders is still in the wasm.
- The toolchain is the workspace's CI toolchain (1.99.1); `SOURCE.json` records the
  `rustc` release used.

CI builds the package on every pull request (the `web` job, artifact `bunko-web`), so a
bunko-ocr change that one of `build.rs`'s edits no longer applies to fails there; so
does one that changes how many functions `build.rs` makes async or how many calls it
awaits (`EXPECTED_ASYNC`). The job then runs `tests/smoke.mjs` in Node on the unpacked
package: synthetic models read four pages to the JSON the #145 head gave, and bad page
sizes and model answers (shapes, lengths, batch, classes) reject `read_page`'s promise
instead of trapping the wasm instance. Every
bunko release carries it as an asset (in `SHA256SUMS`, not in `release.json`).

## The package (layout 1)

`bunko-web-<version>.tar.gz` has one top directory:

```text
bunko-web/SOURCE.json
bunko-web/bunko_web.d.ts
bunko-web/bunko_web.js
bunko-web/bunko_web_bg.wasm
bunko-web/bunko_web_bg.wasm.d.ts
bunko-web/ctc-steps.onnx
```

`SOURCE.json` has, in this order: `about`, `layout` (the number 1), `bunko_version` (the
workspace version), `bunko_commit` (40 hex), `rustc`, `wasm_bindgen`, `build` (the cargo
command above), `target_note`, and `sha256` (each of the five other files → its hex
digest). A change to the file set or to what a key means gets a new layout number.

The package is reproducible: the same commit and toolchain give the same bytes wherever
they are built (the paths remapped as above), and the archive has its entries sorted,
every mtime the commit's time, uid and gid 0, no gzip timestamp.

Mokuro Reader vendors these files from a bunko release (`src/lib/browser-ocr/bunko-web/`
there, with this `SOURCE.json`). Never edit them in the reader: change bunko, release,
and take the new package.

## Parity

`examples/native_pages.rs` runs the server's line road natively (build it with
`--features bunko-ocr/libjpeg`, as the `ocr` flavor ships). Against it, with the pinned
v0.3 models on 24 manga pages, Chrome gave byte-identical page JSON on 22/24 pages and
the same text on 326/327 lines; WebGPU and WASM agreed with each other on every page.
The two differences are onnxruntime-web against native onnxruntime at float precision:
one character of a rotated sound effect that the recognizer gives 0.24 confidence, and
the box of one small `?` moving by a pixel or two. Safari reads JPEGs with ImageIO, not
libjpeg-turbo, so more boxes can move by a pixel there.
