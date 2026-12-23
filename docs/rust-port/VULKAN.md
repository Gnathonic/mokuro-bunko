# The Vulkan route: ncnn

Status: shipped in 0.7.1; ncnn only since 0.8.0-beta.3.

GPUs that no compiled libtorch package covers (AMD Polaris/Vega/RDNA1 on Linux, AMD and
Intel on Windows, an NVIDIA card whose driver is too old for CUDA 13; on request any GPU
with a Vulkan driver) read with **ncnn** Vulkan (`crates/bunko-ncnn`): custom
GEMM/attention kernels, decode loop and KV cache on the GPU. It is fp32 and
text-identical to 0.5.2's torch fp32 on every card measured.

Until 0.8.0-beta.3 the pack also carried a second runtime, ONNX Runtime's WebGPU EP over Dawn.
It was removed under the owner's rule for client-side GPU compilation routes (§4): at best
within a few percent of ncnn on hayai-nova, well behind it on paddle-manga, it lost the
machine benchmarks it ran in, reached one GPU per machine, and was the pack's only reason
to ship Dawn. The machinery that chose between runtimes went with it (the runtime order
`ocr.vulkan_backends`, failing over from one runtime to the next): ncnn passes its
self-test on a device or the device has no Vulkan route. A setting that names `webgpu`
loads and reads as the Vulkan route (bunko-core `WEBGPU_GONE`); a stored `fp32@webgpu`
pick is not usable and the ordinary rule decides.

## 1. The pack

ncnn is **not** linked into `mokuro-bunko`: ncnn + glslang add ~20 MB that only the
machines with such a GPU need. It lives in a download-on-demand backend pack:

```
<storage>/backends/vulkan-<release>/
  pack.json            variant "vulkan", library libbunko_vulkan.so / bunko_vulkan.dll
  libbunko_vulkan.so   crates/bunko-vulkan (cdylib): ncnn (static)
  lib/libgomp.so.1     Linux: ncnn's OpenMP runtime (found through the library's $ORIGIN/lib run path)
  licenses/            ncnn BSD-3, glslang (BSD-3/MIT/Apache-2.0), libgomp (GPL-3.0 + GCC RLE)
```

It exports the libtorch pack's C ABI (`bunko_torch::abi`, ABI 1) unchanged, so the host opens
it with the same loader. Additive JSON fields (old packs and hosts ignore them):

* `DeviceEntry.driver`, `.uuid`, `.backends` (`["ncnn"]` on a device ncnn serves; a pack
  from before 0.8.0-beta.3 may also list `webgpu`, which the host never asks for);
* `LoadOptions.backend` (unset or `ncnn`; a libtorch pack ignores it).

`bt_devices` lists only GPUs (kind `vulkan`, id `gpu:<catalog index>`, arch = PCI ids
`1002:67df`, formats `fp32`); no CPU entry (the host's CPU recognizers come from its libtorch
pack). The catalog comes from the system Vulkan loader (`bunko_vulkan::probe`, `ash`
opened at run time): vendor/device ids, driver name+info, Vulkan version, the largest
device-local heap, `deviceUUID`, PCI address. Software rasterizers are never offered.

## 2. The runtime (`crates/bunko-vulkan/src/backend.rs`, `ncnn.rs`)

ncnn is the pack's one runtime, called directly (no runtime list, no dispatch by name):
`ncnn::serves(catalog)` gives the catalog GPUs it runs on, `ncnn::load(&LoadRequest)` a
`VkRecognizer` (`read_crops(crops, caps)`, `batch()`), `ncnn::version()` the runtime
string that is part of the verdict cache key. `backend::model_files(engine)` lists the
graph files it loads per engine (the release description must list exactly these).

`LoadRequest` = engine, ncnn's graph directory for it, the catalog device, the host files
(`LoadOptions`: tokenizer, position table, patch budget) and the `RecognizerInfo`.

What the adapter needs from `bunko-ncnn` (keep it stable or update the adapter in the same
commit): `bunko_ncnn::devices() -> Vec<VkDevice{index,name,kind,..}>` (loader order,
software rasterizers left out); `NcnnHayai::load(&HayaiFiles{graphs,pos_table,tokenizer},
index, flags, info)`, `.read_crops(&[&Rgb])`; `NcnnPaddle::load(&PaddleFiles{graphs,tokenizer},
index, flags, info)`, `.read_crops(&[&Rgb], caps)`; `self_check(index, flags)`;
`NcnnError::Vram` when the model does not fit the free heap. Flags: 0, or
`FLAG_FP16_STORAGE` (opt-in, not parity). Graph files: whatever `bn_hayai_load` /
`bn_paddle_load` read from `graphs`.

GPU memory: each handle has blob, workspace and staging allocators of its own, and each pair
of GEMM weights has one, shared by the layers that use it. ncnn's own shared allocators keep
their memory until the process ends, and its weight allocator returns none while it lives.
`a_freed_model_gives_its_memory_back` (`bunko-ncnn`, by hand on an AMD card) loads and frees
one model beside another and reads what the kernel's driver says this process holds;
`readers_that_go_give_back_what_their_batches_took` does it with batches of a real model.

Device mapping: ncnn numbers devices in loader order — matched to the catalog by name (n-th
of a name ↔ n-th catalog entry of that name).

## 3. Model files

Per engine, under the model store (manifest ids `vulkan/<engine>/ncnn/<file>`; the release
is `vulkan-models-v1`, whose WebGPU assets are no longer referenced):

| engine | files | size |
|---|---|---|
| hayai-nova | `vision.param/.bin`, `prefill.param` + `step.param` sharing `decoder.bin`, `token_embeddings.f32`, `ncnn.json` (graphs format 2) | 0.60 GB |
| paddle-manga | `vision.param/.bin`, `prefill.param` + `step.param` sharing `decoder.bin`, `embeddings.f32`, `pos_table.f32`, `ncnn.json` (prompt, vocab) | 3.62 GB; needs ~4.6 GiB free VRAM (refused below: `NcnnError::Vram`) |

Host files shared with libtorch (tokenizer, hayai-nova's position table) come from the
existing manifest ids. Self-test goldens: `vulkan/selftest/<engine>.json` (§5).

## 4. Where, candidates, benchmark (host: `crates/bunko-engines/src/vulkan.rs`)

The rule (owner, 0.8.0-beta.3): a route that compiles GPU code on the client must earn its
complexity. Where a CUDA or ROCm pack covers a card, neither Vulkan runtime came near the
pack's best format, so there the pack's formats are the only GPU candidates; the Vulkan
pack serves the machines no libtorch pack covers, where the alternative is the CPU.

* **Where.** The rule is per machine. With `ocr.backend: auto` a machine with any GPU a
  libtorch pack covers (below) does not use the Vulkan pack at all: ncnn is no candidate
  on any of its GPUs, no fallback, and neither the pack nor its graphs is fetched. Its
  other GPUs (a Ryzen's integrated GPU beside a covered Radeon, an Intel iGPU beside a
  covered GeForce, an older AMD card) stay unused; `ocr.backend: vulkan` puts them all on
  ncnn instead. On a machine with no covered GPU (Polaris, Vega, RDNA1, an NVIDIA card
  whose driver is too old for CUDA 13, AMD/Intel on Windows, ...) each GPU the pack
  serves is `gpu:<n>` after the libtorch GPUs, provider `vulkan`, format `fp32` (read
  with ncnn).
* **Placement.** With `auto` such a GPU is placed like any GPU with a format: hayai-nova
  and paddle-manga read there with ncnn once it passes its self-test, and on the CPU
  only where ncnn has no route. No benchmark races ncnn against the CPU: one plain `fp32`
  calls for no precision trial (bunko-sched `needs_bench`), and the GPU-versus-CPU trial
  is the text-box engines' alone (`engine_candidates`). The machine's benchmark still
  tunes the pool widths there, as on any device. A pick named `fp32@ncnn` (older
  processors and stored results; bunko-sched `BACKEND_SEP`) still parses and reads as
  `fp32` with ncnn.
* **Skipped, not failed.** Where ncnn does not load or fails its self-test on a device, the
  device has no Vulkan format, with the reason (verdict cache) — no error to the user, it
  simply is no candidate, and what runs instead (the CPU) is decided as for any device
  without a GPU route. A stored pick the device no longer lists (`fp32@ncnn` from before a
  card counted as covered) is not usable, and the ordinary rule for that decides what
  runs.
* **Overrides.** `ocr.backend: vulkan` (a processor: `MOKURO_OCR_BACKEND=vulkan`) forces
  ncnn on every GPU the pack serves, covered ones included; `cuda`/`rocm` pin libtorch;
  `cpu` the CPU. `ocr.vulkan_backends` and `MOKURO_VULKAN_BACKENDS` are no
  longer used (0.8.0-beta.3): a configuration that still has the key loads, says so once in the
  log and ignores it. This server's OCR worker gets `ocr.backend` from the server when it
  starts (the settings the server runs with, not the file's).
* **Verdicts** are cached in `<backends>/vulkan-state.json` keyed by (runtime, pack release
  + `pack.json` stamp, driver, device UUID, engine, model files' sizes+mtimes): re-tested
  when any of them changes. A new pass takes the place of the passes of earlier keys for
  that runtime, device UUID and engine; failures stay, as an earlier pack or driver can
  come back, and a failure removes no pass but that of its own key. A load refused because
  the card has too little free memory at that moment stores no verdict, as an old pack's
  patch-budget refusal does not. Only another key gets past a failure. Installing the pack again
  (`install-ocr --variant vulkan --force`, then restart Mokuro Bunko; on Windows, stop it
  before the command) normally makes one, as it gives the active pack's `pack.json` a new
  time. If it does not, check whether `MOKURO_VULKAN_PACK` is set: it names
  the pack in use, and the installer writes to the backends directory.
* **A card that is always too small** for an engine is refused again at every session, and the
  session reads on the CPU. The refusal comes before any weights are read. Its reason is in
  the log only: `doctor` and the admin page keep saying "not self-tested yet". `models
  download` keeps planning ncnn's graphs for that engine, not the CPU package, which the
  session fetches itself. With downloads off (`MOKURO_MODELS_DOWNLOAD=0`) and no CPU package
  on disk the engine cannot start. The owner of such a card can fetch that package ahead with
  `MOKURO_OCR_BACKEND=cpu` set for one `mokuro-bunko models download`, which changes no
  setting; `ocr.backend: cpu` (a processor: `MOKURO_OCR_BACKEND=cpu`) stops trying the card,
  for every engine.
* **Covered** is one function for the installer and the engine
  (`bunko_core::gpu_packs::machine_covered`), decided from the hardware: NVIDIA's own
  driver at a version new enough for CUDA 13, or present with its version unread; an AMD
  GPU whose architecture (KFD topology) the ROCm pack carries. An older NVIDIA driver,
  NVK or nouveau is not covered. The engine reads NVIDIA's driver from the Vulkan probe
  and the architectures from KFD, never from what libtorch lists: a covered machine whose
  libtorch pack fails to start reads on the CPU. A machine that already has the Vulkan
  pack simply stops using it.
* **Crash safety:** a marker is written while ncnn loads and self-tests, and again while
  it reads its first batch; a clean open (an installer's start-up check) leaves none. One
  left by a dead process demotes ncnn on that device at the next start (`reap_crashes`;
  for this server's OCR, the next start of its OCR worker).
* **Runtime failure** mid-volume: the first read that fails demotes ncnn on that device
  and ends the session through its ordinary fatal path: nothing of the volume is written,
  and the volume is offered again after the usual retry delay (a failure of the machine,
  not of the volume: it is never parked). The next session on the device reads on the
  CPU. There is no hand-over to the CPU inside a session.
* **Downloads stay on demand.** `install-ocr` fetches the Vulkan pack first and the
  libtorch pack second on a machine no libtorch pack covers (`hwdetect::vulkan_wanted`);
  a machine with a covered GPU fetches no Vulkan pack. The
  background install of `serve` and `processor serve` fetches the libtorch pack alone
  (`MOKURO_INSTALL_NO_EXTRAS=1`) and then the Vulkan pack on its own
  (`install-ocr --variant vulkan --no-models`). That fetch does not mark the machine as
  installing, and a failed one waits before the next try (`.optional-pack.json`;
  `install_ocr::Need::Extra`). The exception is a machine whose only GPU route it is
  (`Need::Extra { route: true }`: `ocr.backend: vulkan`, or a libtorch choice of `cpu`):
  its first fetch is waited for as an install is. ncnn's
  graphs (0.6 GB for hayai-nova, 3.6 GB for paddle-manga) are fetched when a session first needs them
  (`models download` on a Vulkan-only GPU fetches them too).
* **Windows.** Windows lists its GPUs through DXGI: AMD and Intel adapters (no libtorch GPU
  pack exists for them there) get the Vulkan pack and the CPU pack as the floor, NVIDIA goes
  through its driver check as before, the software rasterizer is ignored. A machine with an
  NVIDIA card and an Intel iGPU gets CUDA for the one and the Vulkan pack for the other.

## 5. Self-test

ncnn proves itself on a device before it reads a page: it reads the engine's golden
crops (`vulkan/selftest/<engine>.json`: 16 synthetic Japanese lines rendered from Noto
Sans/Serif CJK by `tools/vulkan_selftest/make_crops.py`, vertical and horizontal, grey and
blurred ones, no copyrighted pages) and must return the golden texts exactly — what libtorch
fp32 on the CPU reads from them (`examples/vulkan_check golden`). Any difference skips
ncnn on that device (cached until runtime/pack/driver/model change). libtorch itself is
the reference and is not self-tested. hayai-nova's goldens are read at patch budget 512: a
recognizer for 256 or 384 self-tests a load at 512 first, then loads at its own budget, and
the verdict serves every budget. A pack from before 0.8.0 refuses budgets other than 512
(0.8.0 loads no such pack: it installs its own; a development pack can still be one);
that refusal is no verdict against ncnn (the session asks for a pack update). Without
the goldens file (an offline copy that lacks it) ncnn reads unverified: the log warns
"no self-test file, not verified", and no verdict is stored, so the self-test runs
once the file is there.

Checking ncnn by hand: `MOKURO_VULKAN_PACK=… MOKURO_VULKAN_MODELS_DIR=…
cargo run -p bunko-engines --example vulkan_check -- check hayai-nova <golden.json>
[--device gpu:N] [--budget 256]` (at a budget other than 512 the
crops that read differently are listed, not failed).

## 6. Surfaces and tests

* `doctor` ("Vulkan runtimes"): the pack, the mode (automatic / forced), per
  Vulkan GPU its driver (RADV or not), ncnn for each engine as candidate or skipped with
  the reason, and where a crash demoted it.
* Admin → This server: "GPU runtimes" row (the same report); "Run it on" offers
  Vulkan (ncnn).
* `install-ocr`: `--variant vulkan`; with a GPU, `--if-needed` installs the Vulkan pack
  first (never fatal) then the libtorch pack. The background installer fetches it
  separately, so a missing Vulkan pack never holds a machine whose libtorch pack works.
* Tests: `bunko-engines` `vulkan::tests` (self-test, cache, mismatch, load failure,
  crash marker, a mid-volume read failure, with a fake ncnn),
  `precision::tests::backend_qualified_formats_resolve_to_a_backend`,
  `bunko-sched` `backend_variants_are_benchmarked_in_every_mode`. End to end (0.7.1,
  desktop 9070 XT, RX 6600, with both runtimes then): server local OCR, the machine
  benchmark, `ocr.backend: vulkan`, a broken runtime and an induced crash
  (`BUNKO_VULKAN_ABORT=<runtime>`, a test hook in the pack) handing over to the next.

## 7. Scorecard

Measured 2026-10-11/12 through the real paths (server local OCR with the machine benchmark,
or `examples/ocr_volume`) on a 196-page manga volume, or its first 20 pages where noted.

| | ncnn |
|---|---|
| hayai-nova parity | 196/196: RX 6600, 6900 XT, 9070 XT, RTX 4060 (Linux), RTX 3070 (Windows); 20/20 through the server (9070 XT, RX 6600) |
| hayai-nova p/s, 196 p, RX 6600 / 6900 XT / 9070 XT | 1.119 / 1.893 / 2.392 (RTX 4060 1.006 = 0.40x CUDA pack; RTX 3070 Win 0.925) |
| paddle-manga parity | exact (196 p, 3201 lines) on RX 6600, 6900 XT, 9070 XT, RTX 4060, RTX 3070 Win; 20/20 through the server (RX 6600) |
| paddle-manga p/s, 196 p, RX 6600 / 6900 XT / 9070 XT | 0.144 / 0.287 / 0.398 (RTX 4060 0.141 = 0.49x CUDA pack; RTX 3070 Win 0.146); needs ~4.6 GiB free VRAM |
| store install + server e2e (`install-ocr --from` a model mirror, autobench, 20 p) | RX 6600 (no ROCm pack): self-test pass both engines, picked for both; 20/20 = libtorch fp32 for both engines |
| Windows 11, RTX 3070, real pack | `install-ocr --variant vulkan --from` a model mirror; `ocr.backend: vulkan`: self-test pass both engines; 20/20 = libtorch fp32 for both engines; 20 p: hayai 17.9 s, paddle 131 s |
| devices served | every catalog GPU (matched by vendor/device id) |
| Windows | shim + pack built on Windows (RTX 3070 runs); AMD/Intel auto-install covered by unit tests only (no such Windows hardware tested); the pack is shut down before the process exits (Windows unloads the Vulkan driver first: without it every process ended 0xC0000005) |
| gfx803 / Polaris | untested (no card; kernels wave-agnostic and self-checked) |
| forced failures (server, 9070 XT, 0.7.1) | induced crash in self-test → demoted at the next start; unloadable graphs → the next runtime (then WebGPU) read it |
| open items | paddle on <4.6 GiB cards reads on the CPU; failed attention self-check = no paddle; fp16 storage opt-in only (176/196 identical); multi-GPU untested; a crash after the first batch is not attributed; not proven on Polaris |
