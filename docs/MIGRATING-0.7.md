# Migrating from 0.5.2 to 0.7

0.7 is a rewrite of the server in Rust. It is a **drop-in over 0.5.2 and
0.5.3 storage** (everything said here about 0.5.2 holds for 0.5.3): point it at the same `config.yaml`, `mokuro.db` and library tree
and it carries on. Readers (Mokuro Reader) keep working against the same
WebDAV and JSON APIs. What changes is how it is installed, which OCR engines
exist, and how OCR processors talk to the library.

## Before you start

- Back up the storage directory (`mokuro.db`, `config.yaml` if it lives
  there, and ideally the library). `mokuro-bunko config path` prints where
  they are.
- Plan to update **processors at the same time**. A 0.5.2 processor cannot
  talk to a 0.7 library (see [Processors](#processors)).
- Decide on a build. **Lite** is the server only (OCR by remote processors)
  and fits a 1 GB VPS. Its only archive is for arm64 Linux; elsewhere it is the
  Docker `-lite` image (`install.sh --flavor lite` fails on x86_64). **Full** adds
  local OCR and the `processor` command; it
  installs its OCR backend by itself in the background once it serves (or run
  `mokuro-bunko install-ocr`, as with 0.5.2). The Linux full build is x86_64 only
  and runs on glibc 2.28+ (Debian 11+, Ubuntu 20.04+, RHEL 8+).
  **arm64 Linux gets the lite build only** for now (0.5.2's pip install ran OCR there):
  OCR for an arm64 library comes from a processor on x86_64 Linux, Windows or a Mac
  with Apple silicon.
  See the [README](../README.md#editions).

## What carries over unchanged

| Thing | Notes |
|---|---|
| `config.yaml` | Same location and format. Every 0.5.2 key still loads. |
| `mokuro.db` | Opened and upgraded in place by 0.5.3's own idempotent steps (a 0.5.2 database gains 0.5.3's `catalog_folders` table; its `catalog_series` is left as it was). |
| Library tree | `library/`, `inbox/`, `users/`, sidecars (`.mokuro`, `.<name>.mokuro`), `.webp` covers, compiled `series.json` / `catalog.json`. |
| Storage defaults | `~/.local/share/mokuro-bunko` (Linux, macOS), `%LOCALAPPDATA%\mokuro-bunko` (Windows); config in `~/.config/mokuro-bunko/config.yaml` (or `$XDG_CONFIG_HOME`), `%LOCALAPPDATA%\mokuro-bunko\config.yaml` (Windows; the portable zip keeps both in its `data\` folder). |
| Accounts, invites, tokens, audit log | In the database. Passwords and bearer tokens keep working. |
| OCR state files | `.ocr-failures.json`, `.ocr-bench.json`, `.ocr-congestion.json` and `processors/*.json` keep their formats. |
| Environment variables | `MOKURO_<SECTION>_<KEY>`, `MOKURO_HOST`, `MOKURO_PORT`, `MOKURO_STORAGE` and `MOKURO_CONFIG` work as before. `MOKURO_NGINX_ACCEL=1` still turns on the nginx offload in the full image; it is now off by default (see [Docker images](#docker-images)). |
| Admin panel, catalog, queue page | The same web pages. The admin panel adds a "This server" tab (local OCR backend, engines and models), an Updates card and the "Upgrade old OCR" settings, and drops the "mokuro env" row. |

## What changed

### The mokuro engine is gone; the new primary is hayai-nova

0.7 ships only Apache-2.0 OCR components: `hayai-nova`, `paddle-manga` and
`ppocr-manga`. The `mokuro` engine (manga-ocr and its GPL
comic-text-detector) was removed, together with the `ctd`, `animetext` and
`rtdetr` detectors.

Your config keeps loading, and the server migrates it when it reads it
(each change is logged as a warning at start; in the admin panel a retired row
shows a "Retired: …" banner):

- A generation row on the `mokuro` engine is kept, **retired**: it never
  runs, it loses `primary`, and its name stays reserved. When it is saved
  back to `config.yaml` it is written disabled.
- When that leaves no runnable primary, a `hayai-nova` primary row is added
  (detector `ppocr-manga`). If you already had a `hayai-nova` layer row, that
  row becomes the primary instead.
- A row on a removed detector (`ctd`, `animetext`, `rtdetr`) is switched to
  the `ppocr-manga` detector.
- A config with no `ocr.generations` at all gets the default: one
  `hayai-nova` primary row.

**Your existing `.mokuro` files are kept and served.** A bare
`<Volume>.mokuro` written by mokuro counts as complete, so nothing re-runs
OCR on a volume that already has one. Only volumes **without** a primary
sidecar are read, by the new primary, and only new uploads get new-engine
text. The two kinds of file look the same to readers; new files record the
engine that wrote them in an `ocr_engine` block.

#### Replacing old OCR (optional, off by default)

To bring the whole library to the new engine, turn on the generation
upgrade:

```yaml
ocr:
  upgrade:
    enabled: true
    replace: [mokuro-legacy, mokuro]   # which kinds of existing primary sidecar to replace
```

(set it in `config.yaml`, or under "Upgrade old OCR" in the admin panel's OCR
settings, which applies it without a restart; there is no environment variable
for it). For every volume whose primary
sidecar was written by an older recipe the server either reuses an existing
layer made by the new engine, or queues an upgrade job behind all ordinary
jobs. The new file replaces the old one outright: the old OCR is not kept, and
0.7 cannot re-create it, so back up the old files first if you need them.
Volumes whose sidecar a person has edited are skipped and listed; an admin can
force one. Volumes whose archive is missing pages are skipped and only counted
(replace the archive with a whole volume). Reading progress is untouched because
the `volume_uuid` is preserved. It is off by default because it rewrites what readers see and
costs OCR time.

### Processors

Remote processors speak **protocol v3**: one WebSocket per processor
(`/_processor/<id>/socket`) plus plain `PUT`s for results. 0.5.2 processors
(protocol v2) and 0.7 libraries refuse each other at registration. Update
the library and every processor to 0.7 together, and install the **full**
build on processor machines (a processor installs its OCR backend into its own
storage by itself, or run `mokuro-bunko install-ocr`, see
[deployment](deployment.md#3-the-processor-machine)); they no longer need Python,
uv, git or a checkout. Your `processor.yaml` keeps working (its `ocr:` section is
ignored).
Processor accounts, names and per-machine profiles are unchanged.

**Reverse proxies must pass the WebSocket upgrade for `/_processor/`.**
Caddy does this on its own. For nginx add `proxy_set_header Upgrade
$http_upgrade;`, `proxy_set_header Connection $connection_upgrade;` (with a
`map` for `$connection_upgrade`) and a long `proxy_read_timeout` on that
location; the bundled `deploy/nginx-internal.conf.template` already does.
Request buffering off and no body size limit for that location still apply.
See [Remote OCR processors behind a proxy](deployment.md#remote-ocr-processors-behind-a-proxy).

### OCR: `install-ocr` installs a backend pack instead of a Python environment

The recognizers still run on torch — libtorch 2.13, the C++ half of the torch 0.5.2
used — but without Python, pip or venvs. `mokuro-bunko install-ocr` (same command
name as 0.5.2) now downloads a **backend pack** for the hardware it finds into
`<storage>/backends/`: `cu130` for NVIDIA GPUs (driver 580 or newer, as 0.5.2's
CUDA 13 torch needed), `rocm7.1` for supported AMD GPUs on Linux, or `cpu`. As in
0.5.2, `ocr.backend` steers it: `auto` follows the hardware, `cpu` stays on the CPU
with a GPU present, `cuda`/`rocm` pick that GPU (or fall back to `cpu` with a hint when
it is not there). Every
file is checked against the signed release manifest; NVIDIA's CUDA libraries come
from NVIDIA's own packages on PyPI, as they did with pip. On the CPU, OCR runs in fp32
as in 0.5.2 (bf16 is an opt-in, a row's `precision: bf16`, on x86-64 CPUs with
AVX-512 BF16 only; other CPUs refuse that row's volumes). `MOKURO_BACKENDS_DIR` moves the packs elsewhere. `--backend cuda|rocm|cpu|auto`
still works (it maps to `--variant cu130|rocm7.1|cpu|auto`); `--engines` and
`--detector` are ignored. It exits non-zero when it cannot install the pack or the
models (0.5.2 fell back from a failed GPU install to the CPU and exited 0). `serve` and `processor serve` run the same install by themselves, in the
background while they already serve, when local OCR needs a backend that is
missing, on any system and in Docker (0.5.2's server installed its OCR environment
on start too); the Docker image itself carries no pack.

The models are downloaded on first use into `<storage>/models/` (or up front by
`install-ocr` / `mokuro-bunko models download`) and verified by sha256. The old
`.ocr-env`, `.ocr-engines-env`, `.pip-cache`, Hugging Face cache and torch
downloads are no longer used and can be deleted.

### Environment variables

| 0.5.2 | 0.7 |
|---|---|
| `MOKURO_THREADS` (request threads, default 50) | Not read. The server is async; `server.threads` (default `min(cores, 4)`) sets the worker threads. |
| `MOKURO_BUNKO_OCR_ENV`, `MOKURO_BUNKO_OCR_ENGINES_ENV`, `MOKURO_BUNKO_MOKURO_SPEC` | Accepted by the Docker entrypoint and ignored. |
| `OCR_AUTO_INSTALL` | The OCR backend is installed by the server itself, in the background, when local OCR needs it (`MOKURO_OCR_AUTO_INSTALL`, default on). `true` keeps that on; `false` (the 0.5.2 Unraid template's default) is noted and ignored, because in 0.5.2 it never stopped the server from installing OCR on start. |
| (new) `MOKURO_OCR_AUTO_INSTALL` | Any full build, Docker included; default `true`. `false`: `serve` and `processor serve` never install a missing backend by themselves; it shows as a problem with an Install button (admin panel, dashboard), or run `mokuro-bunko install-ocr`. |
| `MOKURO_PPOCR_MODELS`, `MOKURO_PPOCR_DOWNLOAD` | Still honoured as aliases of `MOKURO_MODELS_DIR` (a directory of model files to use) and `MOKURO_MODELS_DOWNLOAD` (`0` forbids downloads). |
| `MOKURO_EFT_TRACE` | Not read. |
| `MOKURO_DEBUG` | As in 0.5.2: any value but empty, `0` or `false` logs one line per HTTP request to stderr. For more logging use `MOKURO_LOG` (a log filter such as `debug`, or `info,bunko_server=debug`) or `-v`. |
| `MOKURO_PPOCR_THREADS` / `_SIDE` / `_TILE` / `_PRECISION`, `MOKURO_OCR_STAGE_*` | Not read. Pools and devices are per-row settings (`pools`). |

New: `server.threads`, `server.cache_mb`, `update.check`, `update.channel`,
`update.manifest_url`, `update.auto` (each also settable as `MOKURO_<SECTION>_<KEY>`),
`update.public_key` (`config.yaml` only) and `ocr.upgrade.*` (no environment
variable). `update.channel` defaults to `auto`, which follows the installed build: a
pre-release install sees every later release, pre-release or stable (so a
0.7.0 beta is offered 0.7.0), a stable install only stable releases.
`update.auto` (off by default) lets a self-managed install install a newer release
on its channel at a quiet moment and restart. `ocr.sessions` is accepted and ignored;
`ocr.backend` keeps 0.5.2's values (`auto`, `cuda`, `rocm`, `cpu`, `skip`).
The 0.5 refusals of `ocr.engines`, `ocr.detector`, `ocr.patch_budget` and
`ocr.char_map` still apply.

### Docker images

Images are published as `ghcr.io/gnathonic/mokuro-bunko`:

| Tag | What | Replaces |
|---|---|---|
| `latest`, `<ver>` | Server + local OCR + nginx for downloads; amd64. The OCR backend for the GPU the container is given (none, NVIDIA, AMD) is downloaded on first start | the generic `deploy/Dockerfile` image and the `unraid-cuda` image (`Dockerfile.unraid`) |
| `latest-cuda`, `<ver>-cuda` | The same image under a second tag. 0.5.2 Unraid templates name the locally built `mokuro-bunko:unraid-cuda`, so change their repository (see below) | the `unraid-cuda` image |
| `latest-lite`, `<ver>-lite` | Server only, no OCR, no nginx (12 MB download, 43 MB on disk, ~16 MiB RSS idle); amd64 + arm64 | new |

`PUID`, `PGID`, `UMASK`, `TAKE_OWNERSHIP`, `MOKURO_CONFIG` and the other
`MOKURO_*` variables work as before. Defaults: PUID/PGID 1000:1000 (the Unraid
template passes 99:100, as before; the 0.5.2 CUDA image defaulted to 99:100, so set
`PUID=99 PGID=100` if you ran it without the template);
`MOKURO_CONFIG` defaults to
`/data/config.yaml` (the Unraid template sets `/config/config.yaml`, as before; set it
yourself if you ran the 0.5.2 CUDA image without the template and keep `config.yaml`
in `/config`). Differences:

- The first start installs the OCR backend pack for the GPU the container sees into
  `/data/backends` (a download of ~80 MB for the CPU, ~2 GB for NVIDIA, ~3 GB for
  AMD; 0.4 / 2.5 / 6.8 GB on disk) and the enabled engines' models into
  `/data/models`, instead of 0.5.2's pip-installed torch environments. Later starts
  reuse them, and so does a new image version while the backend is unchanged (the
  0.7.x releases from 0.7.4 on share one; 0.8.0 does not load it and installs its own
  before OCR uses the backend); a version that changes it downloads its pack in the background
  and removes the old one, keeping the models. There is no `nvidia/cuda` base any more (the
  CUDA libraries come with the pack), but an NVIDIA GPU still needs the driver (≥ 580)
  and the container toolkit on the host. **AMD GPUs now work in Docker**:
  `--device /dev/kfd --device /dev/dri`.
- `MOKURO_NGINX_ACCEL` now defaults to **off** in the images (the async
  server does not need it for throughput). Set it to `1` to keep nginx in
  front (useful when nginx serves downloads). The lite image has no nginx and
  ignores it with a warning.
- The container health check is `mokuro-bunko healthcheck`; there is no curl
  or Python in the images. The image licence label now says MPL-2.0.

Unraid: switch the template's repository to `ghcr.io/gnathonic/mokuro-bunko:latest`
(`latest-cuda` is the same image; templates in `deploy/unraid/`). No volume or variable needs to change. The server comes up at once and
downloads the OCR backend (~2 GB for NVIDIA) in the background, where 0.5 made the web UI
wait for its OCR environment; local OCR starts by itself when it is done, and a failed
download is shown in the admin panel with a Retry button instead of stopping anything. For an AMD
GPU replace `--runtime=nvidia` in Extra Parameters with
`--device=/dev/kfd --device=/dev/dri`. The README's [Docker section](../README.md#docker)
has the full list of volumes, variables and GPU prerequisites.

### Installing and updating

There is no Python package any more. Install from a release archive,
`scripts/install.sh`, `scripts/install.ps1`, the Windows portable zip, a
Docker image, or build from source (see the [README](../README.md)).
Self-managed installs (an unpacked tarball, `install.sh` run as a normal user,
the Windows zip or `install.ps1`, the disk image for Apple silicon Macs) update
themselves from the admin panel's Updates card (signed manifest, checksum,
one click). A root `install.sh`
with a system unit is updated by re-running `install.sh`; a binary under
`/usr/bin`, Homebrew or `/nix/store` by its package manager. Docker installs are
told which image to pull.

### Library paths are case-insensitive (as since 0.5.3), on every host

As on Windows, `kingdom/` and `Kingdom/` are one folder: a request in any case
reaches the spelling already on disk, an upload spelled in another case lands in the
existing folder, and a folder or file can be renamed to fix its case (0.8 also on a
Linux casefold disk). Two names are one whenever any supported host would make them
one: full Unicode case folding and canonical normalization (`Straße` and `STRASSE`,
`ſ` and `s`, `ı` and `i`, a decomposed and a composed `é`), and the invisible
default-ignorable characters do not count (`Vol 1` with a zero width space, a joiner,
a direction mark or a variation selector in it is `Vol 1`, as Linux casefold has it).
0.8 behaves the same on every host and probes none: whether a name exists, and which
entry it addresses, is decided from folder listings, never by opening the name and
seeing what the host answers. Bunko makes no second spelling of a name: a write to a
name its folder lists only in another spelling (made by a concurrent request, or one
of your own corrections) answers 409 (`case-variant`; MKCOL 405) on every host. A
volume or series folder renamed to another case outside Bunko stays its uploader's.

Coming straight from 0.5.2 on a case-sensitive host (Linux, Docker), the library may
hold folders or files whose names differ only in case (or only by such invisible
characters). Run `mokuro-bunko doctor` (or read the server's startup log): its "Case
variants" rows name each set, the spelling in use, the hidden ones and the files held
with them. Only one spelling is listed and read, the byte-smallest (`Kingdom/` before
`kingdom/`), in DAV, the catalog, OCR and covers; the others are hidden, and so are the
files of a hidden archive (`v.mokuro`, its layers, `v.webp`, `v.nocover` and the
cloud-root owner's `v.edit.mokuro` for a hidden `v.cbz`) and its accounts' corrections.
Each set is **frozen** until you merge it: nothing changes in it, through any spelling.
Every member, the one in use included, every file the reader's naming rule gives (or
would give) to an archive of the set, and everything inside a member folder: a PUT,
DELETE, MKCOL, COPY, MOVE (from or onto), PROPPATCH or LOCK of any of them answers 409
with the set's names, however the path is spelled (`S/./V.mokuro` too), and so does a
DELETE, COPY or MOVE of a folder holding a set, or onto one, and an upload of a new
volume whose name would take one of the set's files as its own (`V.edit.cbz` beside a
held `V.edit.mokuro`). Reads still work: the spelling in use is served as before. Bunko itself does
no OCR, no upgrade, no cover, `.nocover` or orphan clean-up there, deletes no corrupt
sidecar there, moves no old correction out of it, writes no `series.json` into a member
folder (and a `series.json` update for one answers 409), gives no member series folder
an owner at the first 0.8 start (a series split across `Kingdom/` and `kingdom/` stays
shared, as one with volumes from several accounts does) and changes none of its upload,
OCR, identity or owner records. So `Kingdom/` beside
`kingdom/` gets no new volumes, OCR or corrections until the merge, and `Vol.cbz`
beside `VOL.mokuro` and `vol.mokuro` is held too (deleting it would delete one of
them). Merge them while the server is stopped: move each volume with all its files
(`<stem>.cbz`, its `.mokuro[.gz]` and layer files `<stem>.<layer>.mokuro[.gz]`,
`<stem>.webp`, any `<stem>.nocover`) into the folder in use, or rename the duplicates
apart; the next metadata pass picks them up. Upload ownership and OCR records are keyed
by path, so a merged volume needs its `volume_uploads`, `ocr_sidecars` and
`volume_identities` rows renamed too (an ownership lookup that misses follows a row of
another spelling only once that spelling is no longer listed as an entry of its own,
and the OCR and identity rows do not follow at all). Merging series folders, reconcile
their `series_folder_owners` rows as well: rows are keyed by the series key
(`series_key`: the folder name folded as above, trimmed, each run of whitespace one
space), so `Kingdom/`, `kingdom/`, `Straße/` and `STRASSE/` share one. Keep that one
row, with its `folder_name` the spelling you kept and its `owner_username` the account
that should own it (delete the row to leave the series shared, as adoption left it).
A database from a 0.8 beta, whose rows were keyed by the lowercase name, is rekeyed at
every start. Where two rows come to share a key and their folder names are one name by the
fold, the later recorded is kept (Bunko makes no second spelling of a folder that is there,
so that folder is the newer one). Folder names that also differ in their spaces (`Weiß Kreuz/`,
and `WEISS KREUZ/` with two spaces) are two folders, and both can be there: a row is kept only
when both name the same account, else none, and the series is shared. Doctor reports the
rows that went ("Series owner records merged by the rekey"). Move each account's corrections
from `users/<u>/edits/<hidden spelling>/` to the folder in use the same way. Its
uploader cannot fix that by uploading it again if they have only the Uploader role
(the upload over the merged file is refused) unless an admin, editor or inviter deletes
the merged copy first. Doctor also names any hidden `.bunko-case-<token>-<name>` entry a
case-only rename left when it was interrupted, with the rename that finishes it.

**Which files are a volume's: sidecar names rule 2.** Bunko and Mokuro Reader decide
which files belong to a volume by one shared rule (sidecar names rule 2,
`interop/contract/sidecar-names.json`), asked of the same fold as above: every name is
folded first. So a file that is one name with a volume's OCR file, cover, `.nocover`
marker or layer is that file, however it is spelled: `STRASSE.mokuro` beside
`Straße.cbz` is that volume's OCR file, `Vol1.webp` with a zero width space after `Vol`
is the cover of `Vol1.cbz`, a decomposed `Café.mokuro` beside a composed `Café.cbz` is
its OCR file, and a layer id is read folded too (`V.GCV.mokuro` is layer `gcv`;
`V.EDIT.mokuro` and `V.edit.mokuro` with a zero width space or a dotless `ı` in the id
are the personal correction `edit`, each account's own). For who may write or delete
such a file it is that volume's, as its other files are, and deleting or renaming the
volume takes it along. Every spelling decides exactly as its plain twin: an archive
`V.edit.cbz` with a zero width space in `edit`, or `STRASSE.curated.cbz` beside
`Straße.cbz`, is governed as `V.edit.cbz` and `Straße.curated.cbz` are (whoever controls
that volume controls it, whichever was uploaded first).

What this changes from 0.7 is which volume a listed file is attributed to, nothing
else: no file is renamed, moved or deleted by it. The first 0.8 start of a local library
lists the files concerned in the log, and doctor lists them any time:

- files only the full fold joins with an archive are now that volume's (above);
- a hand-made `V.EDIT.mokuro` or `V.Edit-2.mokuro` in the shared library is now a
  physical correction from before 0.8: adopted into its last writer's own copy like a
  `V.edit.mokuro` (the CHANGELOG's "OCR corrections have their own layer names"), or, with no known
  writer, left in place, hidden and counted;
- where 0.7 also wrote the plain spelling beside it, the two are a case-variant set
  (above).

One kind of name is still refused: a new name whose `.cbz`, `.mokuro`, `.mokuro.gz`,
`.webp` or `.nocover` ending only the fold shows (`V.cb` + a zero width space + `z`,
`V.mo` + a Kelvin sign + `uro`). A PUT, MKCOL, PROPPATCH or LOCK of it, or a COPY or MOVE
onto it, answers 409 (`unsupported-name` in a PUT's verdict) for every account: readers
that do not fold names would never see it as a volume file. One already listed (made by
hand, or before 0.8) is read and written as its fold says and never refused. The
`ambiguous-name` refusals of the 0.8 betas, and their "one volume name per fold" ties,
are gone: with one fold there is nothing left for two rules to disagree about.

**Released Mokuro Readers** pair names without the fold: 1.10.0 and earlier by their
lowercase, 1.11 and 1.12 by their composed form in lowercase, with a layer id taken only as
written. Everything they pair Bunko pairs the same way (but for the last row below), and
every file they write lands on the entry Bunko already lists (a write in another spelling
reaches the listed one), so what any account can write or delete is the same with every
reader. Corrections are kept where such a reader shows them: an account's own is always
listed as `<archive name>.edit.mokuro` (or `.edit-<n>.mokuro`), and a save of a correction
file in the shared folder itself (the `curated` layer; in a cloud library the progress
user's own) is refused with 409 (`case-variant`) while the folder lists that file under a
name 1.11 and 1.12 do not show, such as `V.Curated.mokuro`. The answer names the rename that
settles it (for the `curated` layer an editor or admin does it). A reader that follows rule 2 writes to the listed name and is not refused.
Otherwise released readers only see fewer files:

| Listed in the folder | Bunko 0.8 (rule 2) | Mokuro Reader 1.10.0 | Mokuro Reader 1.11 and 1.12 |
| --- | --- | --- | --- |
| `V.cbz`, `v.MOKURO` | V's OCR file | the same | the same |
| `V.cbz`, `V.GCV.mokuro` | V's layer `gcv` | the same (it lowercases ids) | not seen |
| a composed `Café.cbz`, a decomposed `Café.mokuro` | that volume's file | not seen | the same |
| `Straße.cbz`, `STRASSE.mokuro`; `Vol1.cbz`, `Vol1.webp` with a zero width space | that volume's file | not seen | not seen |
| `V.cbz`, `V.mo` + a zero width space + `kuro` (made before 0.8) | V's OCR file | not seen | not seen |
| `Straße.cbz`, `STRASSE.fix.cbz` and its `Straße.fix.mokuro` | the OCR file of `STRASSE.fix.cbz` | shown as layer `fix` of `Straße.cbz` | shown as layer `fix` of `Straße.cbz` |

Doctor reports both kinds on a local library: "Released readers read these
differently" (Info for files those readers do not see, with the case-only rename that
makes them seen; Warn for an archive whose OCR file they show as another volume's layer,
naming the archive to rename), and "Volume files spelled unlike their archive"
(`vol 1.mokuro` beside `Vol 1.cbz`, with the case-only rename). Nothing there needs
doing: every name keeps working.

Series folders spelled like a reader's per-user name (`history`, `History`,
`goals.json`, `Goals.json`, `volume-data.json`, ...) are hidden in 0.8, from WebDAV
and the catalog alike: those names are each account's own files in every spelling.
Nothing is done to them either (no OCR, covers, clean-up or correction adoption).
Doctor names them; rename them (for example to `History (series)`). An account's own
`Goals.json` or `History/` under `users/<u>/` (made there by hand) is its `goals.json`
or `history/`, kept in its spelling, while it is the only spelling there; beside the
`goals.json` or `history/` Bunko wrote, it is a stray Bunko leaves alone (delete it). In a cloud
library the progress user's reading history and settings are the cloud folder's
`history/`, `goals.json`, ...; while the folder holds one only in another spelling (a
`History/` from 0.7), the progress user's writes to it answer 409 until it is renamed.

The empty `library/thumbnails/` folder every earlier start made is removed at the
first 0.8 start, once (the storage folder then holds `.legacy-thumbnails-checked`);
one that holds anything, or sits beside another spelling of it, stays as an ordinary
folder. `thumbnails`/`Thumbnails` is an ordinary series name in 0.8: an empty
`thumbnails/` series made later stays.

### First-run setup from another computer

This only matters for a new library (an upgraded one already has its admin). 0.5
let the setup page create the admin only from the server machine itself
(`Setup is only allowed from localhost`); in Docker or on a NAS that meant
`docker exec … mokuro-bunko admin add-user` or `mokuro-bunko setup`. 0.7 keeps
localhost working without anything more and adds one way in:

- The **setup code**: while no admin exists, the server prints a new one-time code
  at each start (`First run: create the admin account at http://…/setup (setup code:
  XXXXX-XXXXX)`). Opened from another computer, `/setup` asks for it, then shows the
  same wizard. The code works until an admin exists, a few tries a minute per address (a flood of wrong codes replaces it with a new one in the log rather than locking setup).

### Behaviour fixes you may notice

0.5.2 quirks that were fixed rather than ported (full list in the
[changelog](../CHANGELOG.md)): WebDAV `MOVE`/`COPY`/`DELETE` that used to wipe
data are refused (403/409), the config commands no longer write environment
overrides into `config.yaml`, and the server stops cleanly on SIGTERM
(`docker stop`). Archives named with an upper-case extension (`Vol 1.CBZ`), which
0.5 listed but never made a cover or OCR for, get both after the upgrade.

## Rolling back

0.5.3 and 0.5.2 can still open the database 0.7 has touched (same schema text, row
formats and JSON spellings; 0.5.2 finds its own `catalog_series` table as it left it,
or creates it, and refreshes it on its first pass), and the library files are ordinary files. To
go back:

1. Stop 0.7 (and its processors).
2. Restore your backup if you want the exact old state, or keep the current
   storage.
3. Remove keys 0.5.2 does not know from `config.yaml`: `server.threads`,
   `server.cache_mb` and `ocr.upgrade` (0.5.2 refuses unknown keys inside a
   section; 0.7 writes them only when you changed them from the defaults).
   An `update:` section is ignored by 0.5.2.
4. 0.7 rewrites `config.yaml` only when it saves the config (admin panel,
   setup, `config set`); 0.5.2 loads what it wrote, with `hayai-nova` as the
   primary row. To get mokuro back as the primary engine, set `enabled: true`
   and `primary: true` on the disabled `mokuro` row (or, if there is none, add
   `{name: mokuro, engine: mokuro, primary: true}`), and set `primary: false`
   on the `hayai-nova` row: 0.5.2 refuses more than one enabled primary.
5. Start 0.5.2, with 0.5.2 processors. Sidecars 0.7 wrote, the generation upgrade's
   replacements included, are normal `.mokuro` files that 0.5.2 serves (the upgrade
   keeps no old file to go back to: restore those from your backup).
