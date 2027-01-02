# Faster, smaller incremental releases

Early exploration for the 0.8.1 optimization round, written 2026-12-14. Nothing here
is implemented. Numbers are marked **measured** or **estimate**; the estimates come
from two independent read-only reviews of the tree and the CI logs, which ran no
builds.

## Goal

> A 95% reduction in build times for a release featuring incremental changes. A
> change that fixes some simple GUI stuff without touching the models should be fast
> and small.

Read as two requirements:

- **Fast:** the v0.8.0-beta.1 release run took 41 minutes, so the target is about
  2 minutes (123 s) for a release that does not touch the OCR backends, models or
  packs.
- **Small:** such a release should publish little, and an installed copy should
  download little to update.

## Where the time and the bytes go today (measured)

Release run 49194074480 (v0.8.0-beta.1), GitHub-hosted runners, 41 minutes wall:

| Job | Time | What it spends it on |
|---|---:|---|
| test | 24 min | about 10 min compiling, about 14 min running |
| pack linux-x64-rocm7.1 | 23 min | 13.4 min zstd level 19, 2.5 min download, 1.7 min build |
| build macos | 19 min | 3.7 min xtask, 10.3 min program, 0.7 min window, 0.6 min disk image |
| build windows | 16 min | 3.5 min xtask, 10.6 min program (4.7 min of it the final LTO and link) |
| build-linux-window, then build-linux-full | 3.6 + 11 min | serial: the full build waits for the window |
| other packs | 5 to 11 min each | ncnn is built from source for both Vulkan packs (6 min each) |
| release (after every build) | 7 min | 3.4 min downloading packs, 1.9 min compiling xtask, 1.2 min upload |
| docker (after every build) | 7 min | toolchain, xtask, `bunko-init` twice |

Published bytes: about 4.28 GB, of which the backend packs are 96.6%. The
application archives are 62 MiB (Windows), 33 MiB (Linux x64), 28 MiB (macOS) and
17 MiB (Linux arm64 server).

An installed copy that updates to a release whose packs it can keep already
downloads no pack and no model: only its application archive.

## The same jobs on a 12-core Apple M2 Pro (measured)

Same commit and commands as the hosted macOS jobs, `CARGO_INCREMENTAL=0`:

| Build | M2 Pro | Hosted runner |
|---|---:|---:|
| `xtask dist`, cold | 192 s | 898 s |
| `xtask torch-pack --variant cpu`, cold | 88 s | 392 s |
| `xtask dist`, build folder kept, nothing changed | 5 s | |
| ... one file in `crates/mokuro-bunko/src/gui` edited (1 crate rebuilt) | 65 s | |
| ... one file under `web/` edited (2 crates: bunko-server, mokuro-bunko) | 101 s | |
| ... version bump as a release does it, plus the GUI edit (38 crates rebuilt) | 122 s | |
| Disk image step, including its Python environment | 21 s | 32 s |

Two things follow:

- A machine that keeps its build folder rebuilds a GUI fix in about a minute. That
  is the piece hosted runners cannot give, since they start cold and their dependency
  cache misses often.
- **A real release is slower than the edit alone, because of the version bump.** All
  28 workspace crates inherit the release version, so bumping it recompiles all of
  them: 122 s instead of 65 s. With the disk image that is about 143 s on this
  machine, over the 123 s target before anything is uploaded.

The pack built on that machine was not byte-identical to the hosted one (172 bytes
difference in size). Artifacts are not reproducible across build machines today.

## What both reviews found

Waste in the current setup, by evidence from the logs and the dependency graph:

1. **Unchanged packs are rebuilt, compressed, uploaded and downloaded again on every
   release.** The signed `release.json` already stores a full URL, hash and size for
   every pack part, and `install-ocr` only requires the manifest's version to match
   the program. A new release can therefore list an older release's unchanged packs
   by reference, with no client change, as long as the pack's release is inside the
   range `release_opens_pack` accepts.
2. **xtask is heavy and built about 14 times per release.** It depends on
   `bunko-update`, which brings in reqwest, tokio, rustls and hyper although xtask
   uses only the offline manifest, signature and archive types (192 to 241 packages
   in its graph, about 100 without that edge).
3. **Every version bump recompiles the workspace** (see above).
4. **`web/` is compiled into the server** (`RustEmbed` in
   `crates/bunko-server/src/http/static_files.rs`), so a CSS fix rebuilds every
   binary on every platform and every Docker image.
5. **The Windows zip holds the same 92 MB program twice** (the console and the GUI
   copy differ by two bytes; the updater can already make one from the other).
6. **The window helper must match the release version exactly**
   (`crates/bunko-tray/src/window.rs`), so it is rebuilt for every release, and on
   Linux the full build waits for it.
7. **The test job repeats work**: CI has usually passed on the same tree, the
   workspace is compiled again under three more feature sets, and a few suites
   dominate the run time (`folder_ownership` 160 s, `contract_export` 70 s).
8. **The dependency cache rarely helps release runs.** One review found no cache hit
   in any job of the release, the dry run and a recent CI run (tag runs cannot read
   branch caches, and two branches fill the 10 GiB limit); the other saw hits on
   some CI runs but the same evictions. Not verified further.
9. Smaller items: ncnn rebuilt from source each run, `wasm-bindgen-cli` compiled
   from source (66 s for a 27 s wasm build), the docker job waiting for Windows and
   macOS, `--release` builds of xtask in the manylinux jobs.

The integration tests are still one binary per file on the trunk (180 test targets,
87 in bunko-server). The one-binary-per-crate layout exists on a branch and has not
been merged; the 24-minute test job is the baseline before it.

Both reviews advise against: `panic = "abort"` (the pack ABI catches panics across
the C boundary), incremental compilation in ephemeral CI, unpinning Rust, and
cross-compiling the Windows and macOS programs from Linux.

## Can 95% be met?

**Bytes: yes, with pack references alone.** A GUI-only release would publish about
147 MiB instead of 4.28 GB.

**Time, on hosted runners (estimates):**

| Change | Reachable | What it needs |
|---|---|---|
| Any, packs unchanged | 26 to 33 min | pack references only |
| Rust GUI fix | 4.5 to 6.5 min | plus skipped tests, shared prebuilt xtask, working cache, stable crate versions |
| Rust GUI fix | 2.5 to 4 min | plus LTO off or more codegen units, faster linkers |
| Web-only fix | 45 to 90 s | a signed UI bundle that updates apart from the program |
| Tag of an already built and tested commit | 1 to 3 min | the tag promotes release candidates instead of building |

So on hosted runners the target is met only for web-only fixes with a separate UI
bundle, or by moving the building in front of the tag.

**Time, on the maintainer's own machines with build folders kept (estimates, except
the Mac figures):**

| Change | Estimate | 95%? |
|---|---|---|
| Web-only, separate UI bundle | 25 to 75 s | yes |
| Web-only, UI still embedded | 2 to 4 min | borderline |
| Rust GUI fix, current release profile | 2 to 4 min | at the low end |
| Rust GUI fix, after link and packaging work | 90 to 150 s | credible, unproven |
| Full pack rebuild | 6 to 20 min or more | no; it should be the exception |

The Windows build is the largest unknown: it has not been measured on own hardware,
and it was the slowest link on hosted runners. Upload speed bounds the full rebuild
(4.28 GB takes 5.7 minutes at 100 Mbit/s) but not an application-only release
(about 12 s).

## Building on own hardware

The second review was allowed to plan with the maintainer's machines and a private
Forgejo. Its recommendations:

- **GitHub stays the source of truth and the place of publication**: tags, release
  assets, `release.json` URLs, container images and the Publish workflow.
- **Own machines never register as runners on the public repository.** A fork pull
  request can edit the workflow file itself, so a label or an `if:` is no boundary,
  and a self-hosted runner prints its machine name in public job logs. The private
  side is a separate control repository or coordinator that fetches and verifies the
  approved tag and never runs a workflow taken from the public repository.
- **Start with a small private coordinator** that runs the existing xtask commands
  on one persistent worker per platform, collects hashes and test results, and hands
  verified artifacts to a GitHub job that signs and creates the draft. Forgejo
  Actions can drive the same coordinator later. Porting the GitHub workflows to
  Forgejo unchanged is not advised: the pinned actions (checkout, toolchain, cache,
  artifacts, buildx) each need a replacement.
- **Secrets:** the release signing key stays in a protected GitHub environment and
  is seen only by the signing step. The Google client secrets are compiled into the
  program, so the trusted build workers need them; they should not reach test or
  pack jobs, and release build caches that contain them stay private. Workers sign
  their own results with their own identity, not with the release key.
- **Warm state per worker:** a fixed build path, target folders per target and
  flavor outside the source tree, pinned toolchains, checked download caches, a
  cached ncnn install, a prebuilt xtask. Release caches are written only by release
  jobs. A cold rebuild mode stays, and is run now and then to catch artifacts that
  depend on stale state.
- **Linux builds keep their two environments** (Ubuntu 22.04 for the window,
  manylinux_2_28 for the program and packs) as pinned container images, with CPU,
  memory and I/O limits where the machine does other work.
- **Fallback:** when a worker is offline, a hosted runner builds that platform; the
  release records which producer built each artifact. An old program is never
  substituted for a failed new build.
- **Provenance over reproducibility for now:** record commit, lockfile digest,
  toolchain and SDK versions, container digests and output hashes for each artifact.
  Byte-identical rebuilds across machines are a separate piece of work
  (`torch_pack.rs` picks the zstd thread count from the machine, for one).

## Stages

In the order both reviews converge on, adjusted for own hardware:

1. **Measure the real floor.** Windows cold, unchanged, GUI edit and version bump on
   own hardware; the Linux builds in their containers; the disk image; upload speed.
2. **Pack references in the signed manifest.** A release plan step decides which
   packs need building from their input fingerprints; `xtask manifest` copies the
   verified entries of the previous manifest for the rest; `--require-all` keeps
   meaning "every entry is either built here or explicitly inherited"; Publish checks
   every referenced URL. The fingerprint needs narrowing first: it hashes every
   `[profile.*]` table, so adding the wasm profile changed it.
3. **Stable internal crate versions**, with the release version kept at the program
   boundary, so a bump rebuilds one or two crates. Every `CARGO_PKG_VERSION` use
   needs an audit (user agents, processor registration, update checks).
4. **Take tests and unchanged components off the tag's path**: reuse the CI result
   of the same tree, a window helper checked by protocol version instead of release
   version, a smaller xtask built once, docker started when the Linux binaries exist.
5. **Persistent release workers** behind a private coordinator (previous section).
6. **A separately updatable web UI bundle**, signed, with the embedded copy kept as
   the fallback. This is what makes a GUI fix a matter of seconds and a few hundred
   KiB, and it adds a second version to track (program and UI).
7. Later, by measurement: one program in the Windows update archive, binary deltas,
   LTO and codegen-unit settings, test fixtures (password hashing cost, fixed waits),
   pack compression level for the full rebuilds that remain.

## Open questions for the maintainer

1. Is the target counted from the last source edit, from the tag push, or from
   release approval? Candidate promotion only shortens the last two.
2. Can the Windows and Apple machines be available whenever a release is cut?
3. How much CPU, memory and I/O may release builds take on machines that do other
   work?
4. What upload speed is available towards GitHub?
5. Are separately versioned UI and helper components acceptable?
6. Does signing stay on GitHub, or move to a private signing step?
7. Is attributable provenance enough, or are byte-identical rebuilds a requirement?

## Not yet measured

- Any Windows or Linux build on own hardware.
- The split of the final program build between codegen, LTO and link (`--timings`).
- The effect of LTO and codegen-unit changes on OCR throughput and binary size.
- Test times after the one-binary-per-crate layout lands.
- Binary delta sizes between two real releases.
