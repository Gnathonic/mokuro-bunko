# mokuro-bunko 0.7 — Rust architecture

**Status:** living document; describes the code of 0.7 (released as 0.7.0, 2026-10-11) ·
**Baseline:** Python 0.5.2 (`release/0.5.2`, 199cff5), held to 0.5.3 for library paths
(CONVENTIONS.md)
**Specs of the 0.5.2 behaviour being ported:** `docs/rust-port/spec/*.md`

## Goals (owner, 2026-10-01)

1. Rewrite bunko in Rust, improving the architecture and performance.
2. Licence compliance: no GPL component anywhere in the shipped artifacts.
   mokuro/manga-ocr, comic-text-detector (ctd), AnimeText and rtdetr are removed.
   Remaining OCR: **hayai-nova**, **paddle-manga** (PaddleOCR-VL + manga LoRA) and
   **ppocr-manga** (PP-OCR det + rec), all Apache-2.0. The recognizers (hayai-nova,
   paddle-manga) run on **libtorch**, as 0.5.2's torch did (owner decision 2026-10-02,
   TORCH-BACKEND.md); PP-OCR runs on ONNX Runtime on the CPU.
3. Per-platform release packages: Linux, Windows, macOS, Docker. Android is out of 0.7's
   scope (owner, 2026-10-03; MOBILE.md).
4. Auto-update: the server notifies, and the admin applies an update with one click
   (fully automatic updates are opt-in).
5. **Lean server:** runs on a 1 GB RAM host, with OCR done by processors on other machines.
6. Drop-in over 0.5.2 storage: the same `config.yaml`, SQLite DB, library tree, sidecars,
   and the same reader-facing WebDAV and JSON APIs. The web UIs are reused; 0.7 adds the
   first-run wizard's new steps, the admin panel's **This server** tab and the desktop
   app's local pages (§9).

## Non-goals

- Wire compatibility with 0.5 Python processors. Both sides are Rust, and the processor
  protocol is redesigned (§6, PROTOCOL.md).
- Python OCR environments, venvs, uv, pip-installed torch. All of that is gone; libtorch
  arrives as a backend pack (§8).

## 1. One program, two builds

`mokuro-bunko` is a single executable with subcommands (the same CLI surface as 0.5.2,
plus `update`, `models`, `healthcheck`, `gui` and `tray`; the lite build has no `models`,
`processor` or `tray`). Cargo features choose what is linked in:

| Build | Features | Contains | Released for |
|---|---|---|---|
| **lite** | `--no-default-features` | server, WebDAV, catalog, admin panel, first-run setup, the scheduler for remote processors, the updater, the local control API and app pages | Linux arm64 (static, musl), the lite Docker image (amd64 + arm64) |
| **full** | `ocr`, `tray` (the defaults) | lite + ONNX Runtime on the CPU (PP-OCR), the libtorch pack loader, the engines, local OCR, `processor`, the desktop tray | Linux x86_64 (glibc 2.28+), Windows x86_64, macOS on Apple silicon, the full Docker image (amd64; the release image reuses the Linux x86_64 binary, whose tray goes unused; an image built from source uses `--no-tray`) |

GPU support is not a build: the full binary runs whatever backend pack is installed (§8).
In the lite build the server reads no OCR itself (`Config::processes_locally`); OCR comes
from `mokuro-bunko processor serve` on a full build elsewhere.

`mokuro-bunko` with **no arguments** starts the app (`crates/mokuro-bunko/src/no_args.rs`):
in a desktop session the tray, headless what is configured (`serve`, `processor serve`, or
both), or `setup` in a terminal. On Windows the program ships twice from one build:
`mokuro-bunko.exe` (the app, GUI subsystem: no console window) and
`mokuro-bunko-cli.exe` (console, for terminals); the PE header's subsystem field is the
only difference (PACKAGING.md §1).

## 2. Crates

```
crates/
  bunko-core       config (YAML + MOKURO_* env overrides), the storage layout, roles, the
                   OCR engine and generation registry. No network, no database.
  bunko-db         mokuro.db (rusqlite, bundled): 0.5.3's schema byte for byte, brought
                   up to date on every open by 0.5.3's idempotent steps in one
                   transaction; no migrations of its own (schema_version stays 6, so
                   0.5.x still opens the file). One writer connection + a small read
                   pool, busy/lock retry. Sync.
  bunko-library    the library tree: archives (zip/cbz, dirs), sidecar naming, natural sort,
                   the library index, the metadata compiler (series.json / catalog.json),
                   the reader manifest, the Python/reader semantics they rest on. Sync.
  bunko-dav        WebDAV: the virtual tree (library + per-user progress files), every DAV
                   method, conditional requests and ranges, staged atomic uploads, per-path
                   write locks, the PROPFIND cache; side effects go out through hooks. Async.
  bunko-thumb      cover thumbnails (Pillow-exact contain + Lanczos, lossy WebP); no ONNX
                   Runtime, so the lite server makes covers too.
  bunko-layout     the OCR output stage: line layout, reconcile, the reconciled road's pure
                   half, sidecar dicts and the atomic write, Python json/float semantics.
  bunko-sched      the scheduling math (job order, ETA, congestion, throughput, precision
                   rules) and its three JSON state files. Pure.
  bunko-proto      processor protocol v3 types (serde), shared by server and processor, and
                   the background install's progress (`OcrInstall`).
  bunko-control    the local control API: status / pause / events types, the pause state
                   machine, activity and stats, the 127.0.0.1 listener (token, cookie, SSE).
  bunko-update     release manifest fetch + ed25519 check, self-replace and the layout of an
                   installed copy, backend pack installs, automatic updates.
  bunko-server     axum app: auth, sessions, every JSON API, the embedded web UIs, WebDAV
                   mount, first-run setup (and its setup code), the admin panel with This
                   server, the OCR scheduler + processor API, catalog enrichment, TLS,
                   tunnel, dyndns, update checks, thumbnails. No ONNX Runtime, no libtorch.
  bunko-ocr        [ocr] ONNX Runtime on the CPU: PP-OCR det/rec, page decoding, the model
                   store (manifests compiled in; download + verify).
  bunko-vlm        hayai-nova / paddle-manga host side: line crops, the model facts and host
                   helpers, the `Recognizer` seam (the ONNX recognizers behind the
                   non-default `onnx-vlm` feature).
  bunko-torch      hayai-nova / paddle-manga on libtorch: built per backend pack as a cdylib
                   (`--features libtorch`) with a small C ABI; the workspace build has only
                   the ABI types (`abi`), so the binary never links libtorch.
  bunko-processor  [ocr] the processor runtime: the remote link (WebSocket + HTTP fetch and
                   PUT) and the local one (the server's OCR worker, a child process over a
                   pipe: `worker/`), bench, processor.yaml and the `processor` commands.
  bunko-engines    [ocr] `EnginePipeline`: the staged page pipeline over bunko-ocr, bunko-vlm,
                   bunko-layout and the pack loader (`torch`), devices, precision, model fetch.
  bunko-tray       [tray] the desktop tray: discovery, the control API client, the menu
                   model, supervision of tray.json roles, autostart; a StatusNotifierItem on
                   Linux, tray-icon + muda on Windows and macOS.
  bunko-android    the lite server as a JNI library for the Android app (not released in 0.7).
  mokuro-bunko     the binary: clap CLI, logging, allocator, feature wiring; the background
                   OCR install (`ocr_install.rs`), hardware detection (`hwdetect.rs`), the
                   server's `Machine` (`server_machine.rs`), the app pages (`gui/`), the
                   no-argument start.
  xtask            release tooling: dist, torch-pack, manifest, sign, verify, release notes,
                   licences, docker context (PACKAGING.md).
web/               the frontends (moved from src/mokuro_bunko/*/web, plus the desktop app's
                   `app/`), embedded at build time.
```

Dependency direction (normal dependencies):

- `core ← {db, library, dav, update, server, android, mokuro-bunko}`;
  `{db, library, dav, layout, sched, thumb, control, proto, update} ← server ← android`;
- `proto ← {control, update, server, processor, engines}`;
  `control ← {server, processor, tray, mokuro-bunko}`; `{sched, update} ← processor`;
- `thumb ← ocr`; `vlm ← torch`; `{ocr, vlm, torch (ABI only), layout, processor, sched}
  ← engines`;
- `{core, db, server, update, control} ← mokuro-bunko`, plus `{engines, ocr, processor,
  proto}` with the `ocr` feature and `tray` with the `tray` feature.

The server depends on none of `bunko-ocr`, `bunko-engines` or `bunko-processor`
(`bunko-processor` only for its tests): local OCR, the machine settings and the background
install are wired in by the binary through hooks (§6), which is what keeps the lite build
free of ONNX Runtime.

## 3. Runtime model

- tokio multi-thread runtime; worker threads = `server.threads`, or `min(cores, 4)` when 0;
  at most 64 blocking threads; at most 1024 connections served at once (past that,
  accepting waits). Blocking work (SQLite, archive reads, fs walks, image decode) goes
  through `spawn_blocking`.
- OCR runs in a process of its own (this server's OCR worker, §6, or a processor), on
  dedicated OS threads, never on tokio workers: a volume's pages flow through
  stages (detect → engine → post for hayai-nova and paddle-manga, detect → layout for
  ppocr-manga) that are pools of threads joined by small bounded queues (`bunko-engines`
  `stages.rs`, widths from `plan.rs`). Models are shared: one PP-OCR detector/recognizer
  pair, one recognizer per (engine, package, device, precision) across sessions. No
  process sharding, no pickling.
- Shutdown: a `CancellationToken` stops the services in 0.5.2's order (`server.py
  shutdown_app`); SIGTERM (`docker stop`, systemd) and Ctrl+C both stop the server
  gracefully, also while OCR runs.

## 4. Memory budget (lite build, 1 GB host)

Target, counted as the server's anonymous resident memory (RssAnon in `/proc/<pid>/status`:
its heaps and stacks): ≤ 64 MiB steady with a 10k-volume library, ≤ 256 MiB at peak.
VmRSS adds the resident pages of the executable and its libraries (up to 28 MiB more
here), which the kernel can drop and read again. The lite Docker image's "about 16 MiB idle" is a
freshly started server; with the library measured below the static musl build idles at
24-28 MiB RssAnon after its first pass.

- Responses stream from disk, never buffered; uploads stream to a temp file beside the
  destination, are checked, then renamed (atomic, as 0.5.2 batch 5).
- `server.cache_mb` (default 32) bounds the `Depth: infinity` PROPFIND cache to half
  of it (LRU). The library index gets a quarter as a soft budget: a larger index is
  still kept, with a warning in the log.
- SQLite's page cache is 8 MiB split across all connections; `mmap` stays off.
- mimalloc is the global allocator (returns memory to the OS better than glibc malloc
  under fragmentation; musl's allocator is too slow for the static Linux build). It keeps
  what a thread frees in that thread's heap, and the request runtime's blocking pool has
  up to 64 threads, so the budget relies on these settings of `serve` (`mokuro-bunko`
  `memory.rs`). They are process-wide (transparent huge pages, the C heap's arenas,
  SQLite's allocator), which is sound for the full build only because OCR on the
  server's machine runs in a process of its own (`mokuro-bunko ocr-worker`, §6): `serve`
  never runs ONNX Runtime or libtorch.
  - the server's crates (`bunko-dav`, `bunko-server`, `bunko-store`, `bunko-remote`,
    `mokuro-bunko`) hand their own work to tokio's blocking pool only through
    `bunko_core::mem::spawn_blocking` or `block_in_place`, which end it with a release of
    that thread's heap. What the work allocated from its start decides (the global
    allocator counts it per thread): from 2 MiB up (the root listing, the catalog's
    library page, a parsed sidecar), after work that started 500 ms or more after the
    thread's previous work ended (a trickle), and once the thread has allocated 32 MiB
    since its last forced one (a burst of series pages and listings, each under 2 MiB:
    without this bound it held 210-250 MiB), `mi_collect(true)`, which also returns
    what every arena holds to the system; otherwise (status polls, token checks, a
    series page under load) `mi_collect(false)`, which hands the thread's empty pages
    to the shared arena for the next request on any thread. Each at most every 50 ms per
    thread. `block_in_place` runs the same release on the async worker thread it
    borrows, measured from the closure's start. A forced collect after small work made
    the next requests fault the returned pages back in. Their `clippy.toml` forbids
    tokio's own (`spawn_blocking` of `tokio::task`, `Handle`, `Runtime` and `JoinSet`,
    `block_in_place`). The metadata thread releases the same way after each piece of work.
    Not covered: the runtimes' few async worker threads (outside `block_in_place`), and
    the hops tokio makes on its own: `tokio::fs` (48 call sites; reads of at most 64 KiB
    on the reader paths, 4 KiB for covers, tokio's cap is 2 MiB) and the DNS lookups of
    outgoing HTTP requests. They leave little, and a pool thread that does only those
    exits 2 s after its last;
  - the request runtime's idle blocking threads exit after 2 s: the pool wakes its
    longest-idle thread first, so with tokio's 10 s a trickle of requests kept all 64
    alive;
  - SQLite allocates through mimalloc (`SQLITE_CONFIG_MALLOC`). On the C library's
    `malloc` its 8-10 MiB in use held 25-28 MiB on static musl (where `malloc_trim` and
    `mallopt` do nothing) and 10-21 MiB in glibc's arenas. Its page cache comes from one
    region of 8 MiB (`SQLITE_CONFIG_PAGECACHE`), resident from the first connection on
    (SQLite links every slot into a free list then): spread over the blocking threads'
    pages instead, cached pages left about 20 MiB more at a trickle and idle. With a
    region SQLite caps the page caches of all databases together (the main one,
    analytics, a cloud library's index) at its size: once fewer than 10 slots are free a
    cache reuses its own oldest pages (no difference measured on catalog and listing
    requests with analytics on). Pages that do not fit a slot come from mimalloc;
  - the background runtime purges freed memory every 5 s (an idle server allocates
    nothing that would trigger it), and on glibc trims what is left on the C heap
    (libwebp for cover thumbnails, zstd), in at most two arenas;
  - transparent huge pages are off for `serve` (`PR_SET_THP_DISABLE`). The setting
    survives fork and exec, so `serve` marks the processes it starts
    (`MOKURO_THP_OFF_BY_SERVE`, unless huge pages were off already when it started) and
    every other command of the binary that carries the mark turns them back on first
    (`main.rs`): the OCR worker, `install-ocr --probe` and `update prefetch` run with
    them; a parent's own THP-off passes through; a self-update re-runs `serve`. The other
    programs `serve` starts (`nvidia-smi`, `ldconfig`, the tunnel) keep them off.

  Measured on a synthetic library of 12,800 volumes in 1,100 series (sidecars up to
  28 MB), lite build, 32 cores: 128 clients for 5 min, then 10 requests a second for
  5 min, then 5.5 min idle. RssAnon / VmRSS in MiB; peaks are the highest RssAnon sampled
  each second / the kernel's high-water mark (VmHWM, reset before the load). "Before" is
  the server without these settings, "first fix" the forced release after every piece of
  work:

  | | glibc before | glibc first fix | glibc now | static musl before | static musl now |
  |---|---|---|---|---|---|
  | idle after the first pass | 51 / 78 | 25 / 51 | 34 / 61 | 52-54 / 75-77 | 24 / 46 |
  | under load | 585 / 614 | 117 / 145 | 131 / 160 | 624-647 / 649-672 | 113 / 138 |
  | peak from the load on | 648 / 682 | 167 / 197 | 160 / 190 | 677-680 / 705-713 | 146 / 174 |
  | right after the load | 544 / 573 | 105 / 132 | 131 / 160 | 627-655 / 652-680 | 93 / 118 |
  | trickle (blocking threads alive) | 397 / 426 (68) | 41 / 68 (14) | 45 / 74 (14) | 443-462 / 468-487 (68) | 43 / 68 (14) |
  | idle after it | 111 / 140 | 38 / 66 | 42 / 71 | 121-128 / 146-154 | 39 / 64 |

  One run each for "now" (glibc with other work on the machine, load average 19 at the
  start of the load; static musl on a quiet machine). Without the page-cache region the
  same release read 63 and 57 MiB at the trickle and idle on glibc, 61 and 53 on musl.
  These runs predate the 32 MiB bound. A burst of series listings and pages alone (128
  clients, then 40 requests a second; the machine loaded by other work, so indicative)
  peaked at 397 MiB before, 235 without the bound and 152-162 with it; on a quiet
  machine, at full speed, it is still to be measured.

  Cost, measured on a machine shared with other work, so with counters that do not
  depend on its load: page faults per request (`minflt` of the process, exited threads
  included), user-space instructions per request (a perf counter inherited by every
  thread over the load) and CPU per request (utime + stime of the process), each the
  median of interleaved rounds against "before" (`a85b77a6`, pre-memory-budget). The
  primary mix sends `Accept-Encoding: gzip` on every request, as Mokuro Reader does in a
  browser; the identity mix (no `Accept-Encoding`) is kept alongside it:
  - Before the allocation fixes below, the forced release after the root listing and the
    catalog page (plus the per-request folder-fold tables on every WebDAV path lookup)
    fired constantly under the gzip full mix, taking 181.6 page faults per request
    against 0.26 before, 1.22x CPU per request and 0.89x requests a second (and 184.6
    faults, 1.25x CPU, 0.87x req/s on the identity mix; previously measured on a busier
    machine as 112 faults against 1.9, 1.04x instructions, 1.14x CPU and 0.87x req/s).
  - Cutting the transient allocations on those hot paths — direct XML writing in
    `propfind::walk` without per-property `String`s, writing the gzip header in place
    inside `SyncDeflate`, writing `/catalog/api/library` directly into one pre-sized
    buffer instead of a `Vec<serde_json::Value>` of `Map`s, and skipping `FoldGroups` /
    full root listings when a folder has no fold collision — keeps those requests below
    the 2 MiB forced-release threshold during a burst while leaving the release policy
    and the compressed `Depth: 1` streaming path intact. Measured on 12,880 volumes in
    1,100 series (1,080 series of 11 volumes + 20 of 50; lite glibc release build, 32
    cores, 64 clients, load average 5.0–26.1 across the runs):
    - **gzip full 6-request mix (primary, `Accept-Encoding: gzip` on every request; 5
      interleaved rounds, 2,400 requests each)**: 6.62 M instructions per request
      against 17.61 M before and 17.71 M on the parent memory-budget build (0.38x of
      before), 1.43 ms CPU per request against 2.62 ms before and 3.19 ms on parent
      (0.55x of before, 0.45x of parent), 13.29 page faults per request against 0.26
      before and 181.62 on parent, 4,035 req/s (spread 1,928–4,057, noisy) against
      3,461 before (2,435–3,476) and 3,067 on parent (1,715–3,122);
    - **gzip small queries (OCR status, config, series page, `series.json`, all with
      `Accept-Encoding: gzip`; 5 interleaved rounds, 3,000 requests each)**: 0.63 M
      instructions per request against 2.26 M before (0.28x), 0.46 ms CPU against
      0.63 ms before (0.73x), 0.56 page faults against 0.08 before and 7.29 on parent,
      11,138 req/s (spread 4,243–11,438, noisy) against 10,402 before;
    - **identity full 6-request mix (secondary, no `Accept-Encoding`; 3 interleaved
      rounds, 2,400 requests each)**: 5.27 M instructions per request against 16.26 M
      before and 16.36 M on parent (0.32x of before), 1.33 ms CPU per request against
      2.56 ms before and 3.19 ms on parent (0.52x of before, 0.42x of parent), 13.19
      page faults against 0.26 before and 184.59 on parent, 4,005 req/s (spread
      3,993–4,014) against 3,348 before (3,095–3,447) and 2,924 on parent (2,762–3,041);
    - **memory on the same 12,880-volume library (gzip mix, 64 clients for 30 s full
      mix, 30 s long-series medium burst, 40 s trickle at 10 req/s, 30 s idle; load
      average 14.4–26.1)**: peak RssAnon 161.8 MiB (VmHWM 193.6) against 510.9 MiB
      before and 148.9 MiB on parent; right after the full burst 115.3 MiB against
      501.4 before and 87.8 on parent (the ~28 MiB difference is reusable mimalloc pages
      kept in the shared arenas between 32 MiB forced-release cycles now that listings
      and catalog pages stay below the 2 MiB threshold); after the medium burst 98.8 MiB
      against 121.7 on parent; trickle 40.2 MiB against 349.0 before and 48.1 on parent;
      idle 36.5 MiB against 79.5 before and 38.5 on parent.

  The cold first metadata pass streams each `.mokuro` / `.mokuro.gz` through a 64 KiB
  buffer (`bunko-library` `sidecar_stream.rs`), hashing the raw inflated bytes and
  extracting only the few fields and page counts `compile_volume` needs without building
  the JSON tree. Measured on a cold synthetic library of 1,008 volumes (1,000 medium plus
  dense sidecars of 32-64 MiB, plain and gzipped; glibc lite release build): peak RssAnon
  dropped from 652-677 MiB (VmHWM 677-705 MiB, pass time 9.6-12.0 s) to 16.8-17.4 MiB
  (VmHWM 42.2-43.0 MiB, pass time 2.7-5.6 s; median 3.0 s); on 104 volumes with 28 MiB
  sidecars, from 312.7 MiB (VmHWM 337.7 MiB, 0.92 s) to 16.1 MiB (VmHWM 41.8 MiB, 0.50 s),
  with byte-identical `series.json`, `catalog.json` and cache rows.

  Not addressed: the catalog's library page is still built on a blocking thread and freed
  from another once sent, so up to one page per thread still alive waits for that thread's
  next collect (2-5 MiB at most here: dropping the page on the blocking thread instead
  saved no more).
- The only image decoding on the server is cover thumbnails: one at a time, the decode
  capped, so a hostile "cover" cannot take a small host's memory.
- The same budget applies to a full build's server process: it loads no OCR backend,
  model or GPU runtime. OCR on this machine runs in its worker process (§6), which exits
  when it has had no OCR for a minute, returning its memory and GPU memory.

## 5. HTTP surface

Identical paths, methods, JSON field names and status codes to 0.5.2 (see
`spec/http-webdav.md`, `spec/web-frontend-contract.md`, `spec/db-auth-admin.md`,
`spec/metadata-catalog.md`), minus the removed engine options. New in 0.7:

- `/setup` is the whole first-run wizard (admin account, who may join, remote access,
  OCR on this machine). From another computer it asks for the one-time setup code the
  server logs at each start while no admin exists (`bunko-server` `accounts/setup.rs`).
- `/_admin/api/machine/*`: the admin panel's **This server** tab (OCR backend, engines
  and models, doctor, the log); admin only, CSRF-checked.
- `/_processor/...`: protocol v3 (a WebSocket per processor, result `PUT`s).
- The local control listener (§9) serves `/control/*` and `/app/*` on 127.0.0.1 only;
  it is not part of the public server.

nginx X-Accel offload (`MOKURO_NGINX_ACCEL=1`) is kept (off by default in the images).

## 6. OCR: one scheduler, many processors

0.5.2 had two separate paths: local OCR drove Python runner subprocesses over
JSON-over-stdio, and remote processors used an HTTP API. 0.7 has one path:

```
              ┌──────────── bunko-server ────────────┐
 library ───► │ watcher → JobQueue → Scheduler/ETA    │◄── WebSocket + HTTP (bunko-proto) ── remote processor(s)
              │                   ▲                   │
              │                   └── worker host ────┼── JSON lines over stdin/stdout (full build only)
              └───────────────────────────────────────┘                    │
                                                                  mokuro-bunko ocr-worker
                                                                  (session hub, engines)
```

- A processor (local or remote) reports a profile (engines, devices, measured
  throughput); the scheduler assigns each volume to whichever processor finishes it
  first (0.5.2 semantics, `spec/ocr-scheduling.md`).
- A remote processor holds one WebSocket for every op and event, fetches archives with
  ordinary `GET`s (`Range` / `If-Range` resume) and `PUT`s each finished sidecar before
  its `volume_done` (PROTOCOL.md).
- - The local processor is the same `bunko-processor` code (the session hub over the local
  link, as `local::LocalProcessor` runs it), reading archives from disk, in a child
  process of the server: `mokuro-bunko ocr-worker` (hidden), which speaks JSON lines over
  its standard input and output (`bunko-processor` `worker/wire.rs`, PROTOCOL.md "Local
  processing") and logs on its standard error, which the server logs as its own. The
  server process loads no OCR backend, model or GPU runtime. Its side, `worker::host`,
  looks to the scheduler like a local processor that is always there: the first worker
  starts with the server's OCR (to say what this machine can run), later ones when there
  is a volume or a benchmark to run, and each leaves 60 s after its last session or
  benchmark, returning its memory and GPU memory; one that has grown past its limit is
  replaced between two volumes (PROTOCOL.md "Recycle"). `processor serve` runs its OCR in
  the same worker, kept by the same host. Turning OCR on this machine off,
  removing the backend or stopping the server ends it, and it never outlives the server
  (Linux `PR_SET_PDEATHSIG`, a Windows job object, and everywhere a watch on its parent
  and the end of its input). A worker that crashes is a runner that died for each of
  its ready sessions: the volume it was reading is blamed and the server goes on (a
  session still loading its models, or not the one the server killed the worker for,
  is blamed for nothing).
- The binary plugs the full build into the server through hooks of `bunko-server`:
  `ocr::LocalProcessorFactory` (local OCR: the worker host over `ocr-worker` processes,
  which run `bunko_engines::EnginePipeline`),
  `ocr::BackgroundInstall` (the OCR backend install, `ocr_install.rs`) and
  `machine::Machine` (This server and the setup's OCR step, `server_machine.rs`). The
  lite build passes no `LocalProcessorFactory` or `BackgroundInstall`; its
  `machine::Machine` answers OCR actions with "this build runs no OCR of its own".

## 7. Models

- Two GitHub releases hold the files: `models-v1` (the PP-OCR ONNX files, hayai-nova's
  and paddle-manga's host files, and the ONNX graphs of the deferred path; made by
  `tools/onnx_export/`, MODELS.md) and `torch-models-v1` (the compiled AOTInductor
  packages per target and their shared weights; made by `tools/torch_export/`,
  TORCH-BACKEND.md). Both tools are Python, dev-only, never run on users' machines.
- Their tables (size and sha256 of every file) are compiled into the program (`bunko-ocr`
  `models_release.rs`, `torch_models.json`), so the release's signed manifest covers them;
  new model files arrive only with a new release.
- Files are downloaded on demand into `<storage>/models/` for the enabled generations and
  this machine's devices, resumable and verified; `MOKURO_MODELS_DIR`,
  `MOKURO_MODELS_MIRROR` and `MOKURO_TORCH_MODELS_MIRROR` serve air-gapped hosts.
  Provenance in sidecars records the export id and the source revisions.

## 8. OCR backend: libtorch packs

The binary never links libtorch, so it starts (and serves) with no backend installed. A
**backend pack** (`<storage>/backends/torch-<variant>-2.13.0/`, variant `cpu`, `cu130` or
`rocm7.1`) holds a trimmed libtorch and `libbunko_torch` (the `bunko-torch` cdylib built
against it); `bunko-engines` opens it at run time through its C ABI, in the process that
runs the OCR (the OCR worker of a server or of `processor serve`). A pack belongs to
exactly one release. `install-ocr` installs the pack for this hardware and `ocr.backend`,
and `serve` / `processor serve` run the same install in the background when local OCR
needs a missing backend (a new server only after its first-run setup). An update installs
the program and its pack together. Details: TORCH-BACKEND.md, PACKAGING.md §8.

## 9. One web interface, the local control API and the tray

- **A library server is set up and run from its own web pages**, the same locally, from
  another computer and in Docker: `/setup`, then the admin panel (§5).
- **The local control API** (`bunko-control`): every `serve`, `processor serve` and `gui`
  binds `127.0.0.1:<ephemeral>` and writes `<storage>/.control.json` (port, token).
  `/control/{status,pause,resume,events,stop,ocr-install,login-code}` let the tray and
  the pages see and steer the instance; `/app/*` are the desktop app's local pages (the
  first screen, the processor's pairing, settings and status), signed in with a
  one-time code from `/control/login-code`.
- **The tray** (`bunko-tray`, `mokuro-bunko tray`) is in the program: it finds instances
  through their `.control.json`, shows and pauses them, opens the admin panel, the
  processor and the library, and starts and supervises what `tray.json` lists.

GUI.md has the contract and the behaviour; GUI-COVERAGE.md maps every CLI flag to a page,
a tray item or "CLI-only".

## 10. Packaging & updates

See PACKAGING.md: four downloads per release (Windows zip, macOS disk image for
Apple silicon, Linux x64 tarball, static Linux arm64 server), built by
GitHub Actions, the backend packs, and the Docker images (`lite`, distroless-static; `full`, which downloads its OCR backend pack in
the background once it serves; `-cuda` is a tag of `full`). A signed `release.json`
manifest drives `install.sh`, `install.ps1` and the updater, which installs the program,
its backend pack and its models as one unit.
