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

```sh
cargo build -p bunko-web --target wasm32-unknown-unknown --profile web
wasm-bindgen --target web --out-dir pkg target/wasm32-unknown-unknown/web/bunko_web.wasm
```

`wasm-bindgen` (the CLI) must be the version `Cargo.toml` pins.

## Parity

`examples/native_pages.rs` runs the server's line road natively (build it with
`--features bunko-ocr/libjpeg`, as the `ocr` flavor ships). Against it, with the pinned
v0.3 models on 24 manga pages, Chrome gave byte-identical page JSON on 22/24 pages and
the same text on 326/327 lines; WebGPU and WASM agreed with each other on every page.
The two differences are onnxruntime-web against native onnxruntime at float precision:
one character of a rotated sound effect that the recognizer gives 0.24 confidence, and
the box of one small `?` moving by a pixel or two. Safari reads JPEGs with ImageIO, not
libjpeg-turbo, so more boxes can move by a pixel there.
