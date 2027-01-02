# Troubleshooting

Start here when something doesn't work.

## First step: run the doctor

```bash
mokuro-bunko doctor
doctor.bat                        # Windows zip / portable edition
```

It prints PASS / WARN / FAIL lines, with a fix hint under anything wrong:

- the build (lite or full, and its target)
- config validity (and any note about a migrated 0.5 setting) and storage writability
- ONNX Runtime (full build): the CPU runtime ppocr-manga and the PP-OCR
  detector run on
- OCR backend (full build): which backend pack is in use and where, whether
  it is this release's, whether its files are complete and its host libraries
  present, and whether another pack would use this machine's GPU. With local
  OCR off (`ocr.local_processing: false` or `ocr.backend: skip`), one INFO
  line, `Local OCR: not used`, replaces this check and the next two
- Models (full build): whether the PP-OCR and host model files are downloaded
- Compiled packages (full build, when a hayai-nova or paddle-manga
  generation is enabled): whether the compiled package each one needs on
  this machine's device is on disk, and whether anything here can run it
- free disk space (warns under 2 GB)
- whether the configured port is already in use
- volumes currently failing OCR

Exit code is 0 unless a `FAIL` is found, so scripts can gate on it. On a
processor machine (a `processor.yaml` and no library configuration) it
checks the processor instead: its `processor.yaml`, the backend pack the
processor will load, its models and its disk. `doctor --processor` does
that on a machine that has both.

## Where the logs are

| Log | Location |
|---|---|
| Server log (rotating, 2 MiB x 5) | `<storage>/logs/server.log` |
| More detail (console only; `server.log` stays at info) | `mokuro-bunko -v serve`, or set `MOKURO_LOG`, e.g. `MOKURO_LOG=debug` |
| Failure records (JSON) | `<storage>/.ocr-failures.json` |
| Processor state | `mokuro-bunko processor status --config processor.yaml` (on the processor) |
| Processor log | `<processor storage>/logs/server.log` (default `~/.local/share/mokuro-bunko-processor`, `%LOCALAPPDATA%\mokuro-bunko-processor` on Windows) |
| Processor console output | `journalctl [--user] -u mokuro-bunko-processor` (systemd), `~/Library/Logs/mokuro-bunko-processor.log` (macOS) or its minimized window (Windows) for `processor service --install`, `logs/processor-console.log` (started from the setup page) or `logs/tray-processor-console.log` (started by the tray) in its storage, `docker logs mokuro-bunko-processor` |
| What the desktop app, the tray or the setup page caught | `logs/*-console.log` in the storage: warnings, failed starts and crashes, since `server.log` has the rest (everything, while `server.log` cannot be written) |
| Docker | `docker logs <container>` |

`<storage>` defaults to `%LOCALAPPDATA%\mokuro-bunko` on Windows and
`~/.local/share/mokuro-bunko` on Linux/macOS (portable edition: `data\`
inside the folder). `mokuro-bunko config path` prints the real locations.

## "My volumes never get OCR'd / no .mokuro files appear"

1. Is this a **lite** build, or `ocr.local_processing: false`, or
   `ocr.backend: skip`? Then nothing runs here until a processor connects;
   see "The queue is held" below.
2. Open the Queue page: `http://<server>:8080/queue`. Volumes that failed
   OCR are listed under **Failed** with the reason, attempt count and (for
   admins) the error. (Failed volumes retry with exponential backoff, up to
   1 hour between attempts, so they don't hammer your GPU forever.)
3. Read `<storage>/logs/server.log` around the failure for the engine's
   full error.
4. Run `mokuro-bunko doctor`. The usual causes are no OCR backend pack (then
   hayai-nova and paddle-manga cannot run here; see below) or models that
   could not be downloaded (no internet, a full disk).
5. To force a retry immediately: fix the cause, then replace or touch the
   `.cbz` file (a newer timestamp resets its failure record). A restart does
   not: the records are kept in `<storage>/.ocr-failures.json` (to clear them
   all, stop the server and delete it).
6. A volume whose `.mokuro` names pages its archive does not contain gets no
   extra layers: replace the archive with a complete one.
7. The admin panel's Overview names the OCR files that Bunko cannot use and that
   block OCR: see the next section.

## Bunko says that a file blocks OCR, or that it renamed one

A volume counts as having its OCR text when the file for it is there
(`<volume>.mokuro`, or `<volume>.<model>.mokuro` for another enabled model). When
Bunko cannot use that file, the admin panel's Overview names it with the reason.
Bunko looks at start and every five minutes. What it does in a library on the
server's disk:

| The page says | What Bunko does | What you can do |
|---|---|---|
| `cannot be read (…)` | After 10 to 15 minutes it renames the file to `<name>.unreadable`, and OCR makes the text again | Repair the cause: usually the file's permissions or owner, else the disk or the network share |
| `… and cannot be renamed (…)` | Tries again at every look | Give Bunko the right to write in the folder, or move the file out of the library |
| `… Bunko renames it once OCR can run …` (or `deletes`) | Nothing makes the text again now: this server runs no OCR itself, or that has not started, and no processor is connected. So Bunko leaves the file, whatever is wrong with it, and goes on once OCR can run. The page can say this for a moment after a start | Connect a processor or turn on this server's own OCR (see [below](#the-queue-is-held--no-processor-connected)), or repair the file yourself |
| `… and names 2 pages that the volume's archive does not have` | Leaves the file, also one of its own: the part of it that can still be read has text of pages that OCR could not read again. `at least` says that the file may name more, in a part that cannot be read. When the names hardly match the archive's, the pages may have been renamed, and in a compressed file with wrong bytes a name may be wrong: then only pages that cannot be among the archive's other images count | Replace the archive with a complete one: Bunko goes on at the next look. If there is none, repair the file, or move it out of the library so that OCR reads the pages that are there |
| `… and the volume's archive cannot be read either (…)` | Leaves the file: OCR could not make the text again | Repair the archive or replace it |
| `… and a folder above it cannot be listed (…)` | Leaves the file until the folder can be listed | Repair the folder's permissions or owner, else the disk or the network share |
| `damaged` | Deletes the file if it is Bunko's own and has not changed since Bunko wrote it. Any other may hold corrections: Bunko renames it to `<name>.unreadable`. OCR then makes the text again. This happens at start, or at the first look at which OCR can run, if the file has not changed for ten minutes, else once it has stayed the same for 10 to 15 minutes | If it was renamed and you want what is in it, repair it and put it back (see below) |
| `has characters that are not UTF-8` | Renames the file in the same way, also one that Bunko wrote: the text is there, but some of its characters are damaged, or all of it is in another encoding (Shift_JIS, for example). Until OCR has made the new text, Mokuro Reader shows none for this volume, also where it showed this one | Save it as UTF-8, look for damaged characters, and put it back (see below) |
| `compressed, but its name has no .gz`, `not compressed, but its name has .gz` | Leaves it: the text is whole | Correct the name: `<volume>.mokuro.gz` for a compressed file, else `<volume>.mokuro`. Do not compress it again |
| `compressed more than once` | Leaves it: the text is whole | Unpack it until it is plain text, and name that `<volume>.mokuro` |
| `not saved as plain UTF-8` | Leaves it: the text is whole, but saved as UTF-16 or with more than one byte-order mark | Save it again as UTF-8 without a byte-order mark |
| `longer than its text, with other data behind it` | Leaves it: the text is whole | Unpack it if it is compressed, and delete what follows the `}` that ends the text |
| `larger than 256 MiB`, `not an OCR file` (it has no list of pages), `a folder has this name` | Leaves it | Move it out of the library |

**A damaged file that blocks nothing** is, for example, a correction, a file made by hand
or that of a model that is switched off. At start Bunko looks for these too. It deletes
only those of its own that have not changed since it wrote them; the log names each. The
others stay where they are, and the page says "may hold corrections, so Bunko keeps it"
until you repair the file or move it out of the library. They do not hold up OCR.

One of its own also stays while OCR cannot run, or while its volume's archive cannot be
read or lacks pages that the file names. For the archive the page says "waits for its
volume's archive"; Bunko deletes the file once the archive is whole and OCR can run.
It also deletes the file when the volume has no archive any more: at once at a start, else
after 10 to 15 minutes. So put a new archive in place before you start the server.

Bunko knows a file as its own by its record of the OCR files it wrote and by the file's
date. When it cannot tell, it keeps the file.

When more than five files that block OCR cannot be read, Bunko renames and deletes
nothing: that is usually one wrong permission, or a disk or network share in trouble. A
folder that cannot be listed counts as one file, unless its name starts with a dot.
Before it deletes or renames a file for being damaged or for its characters, Bunko also
counts the other `.mokuro` files it could not read, which the log names. At five or fewer
it goes on by itself.

While five renamed files that it could not read are in the library, even when they can be
read again, Bunko renames no more that cannot be read: put them back, move them out or
delete them first. Files it renamed as damaged or for their characters do not count here,
and more of those are still renamed. After a restart Bunko goes by what a renamed file
holds then: one that you have repaired counts until you put it back, one that is damaged
does not.

When something puts the same damaged file back again and again (a mirror of another
folder, for example), Bunko keeps one renamed copy of it. OCR makes the text again each
time, so repair the file where it comes from.

**Not on the page** (some of it is in the log): a volume or a model gets no text either

- while a folder on the way to it cannot be listed;
- when two names in a folder count as one name: they differ only in upper and lower case,
  or as `Straße` and `STRASSE` do. `mokuro-bunko doctor` lists these.

When the storage takes no OCR file of the volume's name, the volume is listed as failed,
with that reason:
[Names Bunko shows another way](configuration.md#names-bunko-shows-another-way).

**In a connected folder or a cloud library** Bunko renames and deletes nothing. Repair
the file there, or move it out of the library so that OCR makes the text again. The page
names only:

- the main file (`<volume>.mokuro`) of a volume that is directly in a series' folder,
  unless all that is wrong with it is that it has no list of pages;
- a folder that has an OCR file's name.

A name with a `␛` in it is another one in the storage:
[the table](configuration.md#names-bunko-shows-another-way) says which.

The page does not name the files of other models, nor those of volumes in a folder inside a
series' folder or at the top of the library. When such a volume gets no text, look at its
files yourself. Bunko also does not see links in a connected folder: where a link has an
OCR file's name, put the file itself.

**To put a renamed file back.** Any corrections are in the renamed file only; the new text
does not have them. First repair what the page names as the reason. A damaged file is JSON
text that breaks off or has a mistake in it; if you have a backup of the file, take that.
The page says `can be read again` when it can (Bunko looks once an hour, and at start).
Then, in the volume's folder:

1. Move the new file (`<volume>.mokuro`) out of the library, if there is one.
2. Take `.unreadable` (or `.unreadable-2`, …) off the end of the renamed file's name. If
   the name was too long for that ending, `…` stands in place of its beginning: put the
   beginning back too, so that the name is the volume's again.

If you do not need it, delete it. It also stays when you delete the volume alone.

## "The queue is held" / "No processor connected"

The server runs no OCR of its own when it is a lite build,
`ocr.local_processing` is `false` or `ocr.backend` is `skip`; it waits for a
remote processor. The queue page and the admin panel then say "No processor
connected since …". Either start a processor (`mokuro-bunko processor setup`
on a machine with a full build, see
[deployment](deployment.md#remote-ocr-processors)) or use a full build with
local processing on and restart.

## "No backend pack installed"

`doctor` warns `OCR backend: no backend pack installed in <storage>/backends
(...)`, the server log says `no libtorch backend pack in ... (install one with
'mokuro-bunko install-ocr')`, and `models download` reports `compiled
packages: FAILED: the OCR backend is not installed`. The full build does not
contain libtorch, which hayai-nova and paddle-manga run on; until a pack is
installed they are not offered on this machine (ppocr-manga still runs, and
remote processors still work). Run:

```bash
mokuro-bunko install-ocr
```

It prints the pack it chose and why (`OCR backend: cu130 (NVIDIA GeForce RTX
4090 (driver 595.58.03))`), downloads it, checks it against the signed
release manifest and fetches the models. If Bunko was running, restart it, or
press Install in the admin panel, which finds the pack in place and starts OCR:
where there was no pack before, a server or processor can go on saying that none
is installed. Without a restart, a server that is running uses the
new pack the next time its OCR worker starts (the worker exits a minute after
its last volume, and the next volume it can read starts a new one). When that worker offers
other engines or devices (hayai-nova and paddle-manga, where there was no pack
before), the server registers this machine again with them as soon as the
volumes in flight on it are done, holding new ones meanwhile; the log says
`this server's OCR worker offers other engines or devices than when its OCR
started` and then `This server's OCR worker says it runs other engines or
devices than this machine registered with: registering it again once its
volumes in flight are done`. To use the new pack at once, turn OCR on this
machine off and on in the admin panel's **This server**. `install-ocr --list`
shows what it detects without installing anything.

- **"release X has no <variant> backend pack for <target>"**: there are packs
  for Linux x86_64 (`cpu`, `cu130`, `rocm7.1`), Windows x86_64 (`cpu`,
  `cu130`) and macOS on Apple silicon (`cpu`) only.
- **"... is release X, not Y"** or **"the archive holds the backend pack of
  mokuro-bunko X; release Y opens the packs of A to Y"**: the pack must come from
  the running version's release, or an earlier one that builds the same pack (for
  0.8.0, 0.8.0-beta.4 and later: no pack of 0.7.x or of an earlier 0.8.0 beta loads, and `install-ocr` replaces it). A source build of an unreleased version needs its own pack
  (`cargo run -p xtask -- torch-pack --variant <variant>` writes it to
  `dist/`; then `install-ocr --from dist`).
- **A host without internet**: download the pack archive
  (`mokuro-bunko-backend-<version>-<platform>-<variant>.tar.zst`, or its numbered
  parts) and, for `cu130`, the NVIDIA wheels listed under `external` in its
  `pack.json` (PyPI file names) into one directory elsewhere, then
  `mokuro-bunko install-ocr --from <dir>`. Add `release.json` and
  `release.json.sig` to check the archive against the signed manifest; without
  them only the pack's own checksums are checked. A wheel missing from the
  directory is fetched from PyPI. To have every install take the pack from
  there (the setup wizard's, the server's in the background, `install-ocr
  --if-needed` in Docker), set `ocr.install_from: <dir>` in the config, or
  `MOKURO_OCR_INSTALL_FROM=<dir>` in the environment (a processor's too): each
  install then does what `--from <dir>` does, checks and warning included, and
  says so in its log. Model files that lie in the folder under their release
  names are used; the others still download from their usual place, so a host
  with no internet at all also needs `MOKURO_MODELS_DIR` (see [OCR
  models](configuration.md#ocr-models)). A build that is not published (a test
  build) has no release to fetch from: point the variable at the folder of its
  packs.
- **A processor machine**: `install-ocr` installs into the processor's own
  storage when the machine has a `processor.yaml` and no library
  configuration, or with `install-ocr --processor`. The processor also finds
  a pack in the default library storage, for example one installed before
  `processor setup` (see [deployment](deployment.md#3-the-processor-machine)).
- **Installing in the background** (Docker, or any `serve` / `processor
  serve` whose enabled generations need a backend that is missing): the
  server serves meanwhile; the progress is in the log (`OCR install: ...`
  lines), the admin panel (OCR hardware and Processors), the
  dashboard and the tray. Nothing is installed when `MOKURO_OCR_AUTO_INSTALL=false`
  (the admin panel then offers Install), when local OCR is off
  (`MOKURO_OCR_BACKEND=skip`, `MOKURO_OCR_LOCAL_PROCESSING=false`), or on a new
  server before its first-run setup (its OCR step decides and installs, part by
  part, before it finishes or in the background after). A failed
  install is a problem with a Retry button and is tried again at the next
  start. Network and checksum errors are also retried after 5, 15 and 60
  minutes; failures only you can fix (no disk space, the NVIDIA driver, no
  pack for this machine, a pack that does not load) are not.
  `docker exec <container> mokuro-bunko install-ocr` installs it by hand
  (local OCR then starts with the next Retry or restart).
- **A processor that stays "installing OCR backend: NN%"** in the library's
  processor list is downloading its own backend; it takes work as soon as
  that is done.
- **"OCR backend: ... files are missing or damaged"** (a FAIL), or a pack
  that fails to load: `mokuro-bunko install-ocr --force` downloads and checks
  it again.

## The wrong pack for this GPU, or the GPU is not used

- `doctor` warns `...; the cu130 pack would use this machine's GPU` (or
  `rocm7.1`): a CPU pack (or the other vendor's) is installed. Install the
  right one with the command it prints, e.g.
  `mokuro-bunko install-ocr --variant cu130`, and restart. A GPU pack also
  runs on the CPU, so the other direction needs nothing.
- **NVIDIA driver too old**: `install-ocr` says `OCR backend: cpu (<GPU> with
  driver 550.120: too old for CUDA 13)` and `Update the NVIDIA driver to
  580.65 or newer to OCR on the GPU, then run install-ocr again.` The `cu130`
  pack needs driver 580 or newer (`nvidia-smi` shows it). With an older
  driver an installed `cu130` pack runs on the CPU only. The server log then
  warns `libtorch backend: cuda libtorch is loaded but sees no GPU`; `doctor`
  and `install-ocr` name the driver.
- **GPUs older than Turing** (GTX 10xx and older): there are no compiled
  packages for them. OCR runs on the CPU; `models download` says
  `note: running on the CPU: ...`.
- **AMD**: only Linux, and only RX 6000 (gfx1030, gfx1031, gfx1032, gfx1034), RX 7000
  (gfx1100 to gfx1102) and RX 9000 (gfx1200, gfx1201). Another card gives
  `AMD gfx906 is not one of the supported ROCm GPUs (...)` and the `cpu`
  pack. On Windows an AMD or Intel GPU runs OCR on the CPU.
- **A hidden GPU**: `install-ocr` says `no GPU visible: AMD gfx1201 (hidden by
  HIP_VISIBLE_DEVICES="")`. `HIP_VISIBLE_DEVICES` and `ROCR_VISIBLE_DEVICES`
  apply to AMD GPUs, `CUDA_VISIBLE_DEVICES` to NVIDIA GPUs (and to AMD ones
  when `HIP_VISIBLE_DEVICES` is unset). Set to an empty value, or to a list
  starting with a negative entry such as `-1`, each hides every GPU it
  applies to; unset them.
- `ocr.backend` (or `serve --ocr`) limits the devices: `cuda`, `rocm` or
  `cpu` (the CPU is always allowed). `directml` and `coreml` are accepted
  for old configs, but no release has those runtimes, so they leave only the
  CPU: use `auto`. `webgpu` (removed in 0.8.0-beta.3) is read as `vulkan`.
- In Docker, a GPU the container was not given does not count: NVIDIA
  needs `--gpus all` (or `--runtime=nvidia` with `NVIDIA_VISIBLE_DEVICES`)
  and `NVIDIA_DRIVER_CAPABILITIES=compute,utility` (the image sets it); AMD
  needs `--device /dev/kfd --device /dev/dri`. `install-ocr --list` names a
  GPU the host has but the container cannot use under `Hidden:`, with the
  flag that passes it in: `docker run --rm --gpus all
  ghcr.io/gnathonic/mokuro-bunko:latest install-ocr --list`. After adding
  the GPU, restart the container: it installs that GPU's pack on start.
- `mokuro-bunko --version` prints the build; `doctor`'s `OCR backend` line
  shows the pack in use and what this machine would want, and the server log
  lists the devices the pack found when it loaded (`libtorch backend <variant>
  (...) loaded in ...: ...`).

## paddle-manga is slow on the CPU

paddle-manga runs on the CPU, as in 0.5.2, but much more slowly than hayai-nova.
Prefer hayai-nova for everyday CPU reading and add paddle-manga for difficult
pages. Its CPU package downloads 3.6 GB of weights (fp32; the same files its GPU
packages use) and needs about 6 GB of RAM while it reads. The processor's OCR pages and the
admin panel's pools table say so where the CPU is picked for it.

On a machine without a GPU, use hayai-nova (the default) for the library's
primary generation. Keep a paddle-manga generation only if you want its
reading as an extra layer and can wait for it, or connect a
[processor](deployment.md#remote-ocr-processors) with a GPU to run it.

## ROCm: missing host libraries, RX 6600/6700

- `install-ocr` warns `this rocm7.1 pack needs these libraries from the
  system, which were not found: libnuma.so ...` and `doctor` warns
  `missing host libraries: ...`. The ROCm runtime needs `libnuma`, including
  the unversioned `libnuma.so`. Install it (Debian/Ubuntu:
  `sudo apt install libnuma-dev`, Arch: `sudo pacman -S numactl`;
  `install-ocr` prints the package names of whatever is missing) and restart.
- The user running the server or processor must be able to open the GPU:
  add it to the `video` and `render` groups and log in again.
- An RX 6400 to 6700-class card (gfx1031, gfx1032, gfx1034) runs the gfx1030 kernels. The
  backend sets `HSA_OVERRIDE_GFX_VERSION=10.3.0` itself when the variable is
  unset (`doctor`'s `Compiled packages` line says
  `HSA_OVERRIDE_GFX_VERSION=10.3.0 set`); nothing to configure. A different
  value you set yourself is kept, and `install-ocr` warns about it: unset it
  or set `10.3.0`.
- The backend also sets `MIOPEN_FIND_MODE=FAST` when the variable is unset
  (the log says `libtorch backend: MIOPEN_FIND_MODE=FAST`). By default MIOpen, the
  ROCm library that runs the convolutions, times several methods for every
  new input shape before it uses one, which makes the first pages of each new
  page size slow and can make a benchmark on a fresh card put the work on the
  CPU. `FAST` uses MIOpen's own choice for a new shape at once. Some models
  read slower this way once the card is warmed up; a value you set yourself
  (`NORMAL` to search as before) is kept.
- The backend also sets `GPU_PINNED_MIN_XFER_SIZE=1000000` when the variable is
  unset or empty (the log says `libtorch backend: GPU_PINNED_MIN_XFER_SIZE=1000000`).
  The value is in MiB, larger than any copy, so the ROCm runtime copies a model's
  weights to the card through its own staging buffers instead of locking the
  program's memory pages and letting the card read them directly. Without it the
  program could hand those pages back to the system mid-copy: the card stopped with
  `Memory access fault by GPU node`, the OCR worker restarted, and the volume was read
  again. A value you set yourself is kept.
- The backend also sets `ROCPROFILER_REGISTER_ENABLED=0` when the variable is unset or
  empty. The ROCm build of libtorch carries a profiler that keeps a record of every
  model ever loaded, which made a long-running OCR worker grow. Set it to `1` to
  attach a ROCm profiler to the program.

## `doctor`: "Compiled packages" FAIL

The recognizers load **compiled packages**, one per engine, precision and
device type (e.g. `linux-cuda-sm_80`, `linux-rocm-gfx1201`,
`linux-cpu-x86_64-v3`), downloaded into `<storage>/models/torch/`. NVIDIA
packages exist for sm_75 and sm_80; newer cards (sm_86, sm_89, sm_120) use the
sm_80 one.

- **`NOT DOWNLOADED: hayai-nova bf16 on gpu:0 (...)`**: the package an enabled
  generation needs is not on disk yet. OCR would download it on first use;
  `mokuro-bunko models download` fetches it now. A package counts as on disk
  only with the weights it binds: `weights-vision.safetensors` and
  `weights-decoder.safetensors` in its engine/precision folder, shared by every
  package (GPU and CPU) of that engine and precision. If only those are named,
  they were deleted or never fetched; `models download` gets them.
- **`NOT RUNNABLE HERE: ...`**: no device here can run that row, e.g. a forced
  precision the hardware lacks, or an x86_64 CPU without AVX2 and FMA (the CPU
  packages are built for x86-64-v3; the Linux-only bf16 one needs AVX-512 with
  AVX512_BF16, so use fp32 on other CPUs). If no pack is installed, run
  `mokuro-bunko install-ocr`; otherwise use another precision for the row, or
  a processor on other hardware.

## Models do not download

The first OCR run (or `mokuro-bunko install-ocr`, or
`mokuro-bunko models download`) fetches the PP-OCR ONNX files, the
recognizers' host files and the compiled packages for this machine's device
into `<storage>/models/`, verifies each file's sha256 and unpacks the
packages there. `models download` lists each file as `ok` or `FAILED: ...` and
exits non-zero when anything failed. If it fails:

- check the machine can reach the internet (GitHub release assets and, for
  upstream files, Hugging Face), and that the disk has room (hayai-nova about
  0.6 GB in fp32 and 0.3 GB in bf16/fp16; paddle-manga about 3.6 GB in fp32,
  on the CPU too, and 1.8 GB in bf16/fp16);
- **"no compiled <engine> <precision> package for this device (looked for
  ...)"**: the release has no package for this device type; see
  ["Compiled packages" FAIL](#doctor-compiled-packages-fail) above;
- on a host without internet, download the files elsewhere and point
  `MOKURO_MODELS_DIR` at the directory, or copy them into `<storage>/models/`
  in its own layout (`torch/<engine>/<precision>/<target>/<role>.pt2` with the
  `weights-*.safetensors` one level up, `ppocr-manga/<file>`, the `models-v1`
  files flat);
  `MOKURO_TORCH_MODELS_MIRROR` names a directory (or a base URL) holding the
  compiled packages' release assets under their release names, and
  `MOKURO_MODELS_MIRROR` does the same for the `models-v1` files. Simplest: put
  the backend pack archive and all those files in one folder and run
  `mokuro-bunko install-ocr --from <folder>`, which uses the folder for both
  (the processor's OCR install page, "Install from a folder", does the same;
  without `--from`, `install-ocr` and the background install use an
  `ocr-offline` folder next to the program, in the macOS app
  `Contents/Resources/ocr-offline`, when it holds a pack archive);
- `mokuro-bunko models verify` re-checks every file; delete a damaged one
  (`MISMATCH`) and download again;
- `MOKURO_MODELS_DOWNLOAD=0` forbids downloading (unset it); `doctor` then
  says `downloads are off (MOKURO_MODELS_DOWNLOAD)`.

## The pack stopped loading after an update

A release opens its own backend pack and those of earlier releases that build the same
pack, never a later one's ([the rule](configuration.md#automatic-updates), under "A
release is one unit"). After a manual copy of a new executable, or with an old pack
pinned with `MOKURO_TORCH_PACK`, the log or `doctor` can say `the backend pack is from
mokuro-bunko A, this is B, which opens the packs of O to B`. If `MOKURO_TORCH_PACK` is
set, unset it. The next start then installs this release's pack in the background; with
`MOKURO_OCR_AUTO_INSTALL=false`, press Install in the admin panel (on a processor,
in its dashboard), or run `mokuro-bunko install-ocr` (it installs this release's
pack and removes older ones of the same variant) and restart.

The admin panel's **Update** button, `update apply` and automatic updates install
the program and its pack together, so this does not happen with them; an
automatic update whose new pack does not load rolls back to the previous release
and says so (see
[Automatic updates](configuration.md#automatic-updates)). The backend's
interface version is checked second (`... implements backend ABI N, this
mokuro-bunko needs ABI M`). A pack built outside a release (no `bunko_version`
in its `pack.json`) is accepted by any build, for development.
Other load errors:

- **`libtorch libraries from outside the pack were loaded (...)`**: another
  libtorch on `LD_LIBRARY_PATH` or `LD_PRELOAD` was picked up; remove it from
  the server's environment.
- **`<library> is missing: neither the pack nor this system provides it`**:
  reinstall the pack (`install-ocr --force`); `doctor` lists missing host
  libraries.
- **`built for a newer system: needs GLIBC_2.xx`**: the full build and the
  Linux packs need glibc 2.28 or newer (Debian 11+, Ubuntu 20.04+, RHEL 8+).

## "This server's OCR worker holds X GB of memory"

```text
This server's OCR worker holds 8.1 GB of memory after 412 min and 96 session(s), more than its limit of 8.0 GB (ocr.worker_memory_mb): it takes no new work, finishes what it is reading, and a new one replaces it
This server's OCR worker (pid 1234) stopped and gave its memory back
```

Nothing is wrong. The process that runs the OCR slowly holds more memory while it
works and gives it back only when it exits, so on a long queue it is replaced now
and then, always between two volumes. Until the new one can start, the list of
processors says "Replacing OCR worker" (a library older than this processor says that
its owner paused it), and the queue goes on by itself after that. `has run 250 sessions in ... min` is the same
replacement by number of OCR sessions. No volume fails, is lost or is read twice;
the new process loads the models again, which takes a moment. On a processor the
lines say `This processor's OCR worker` and name `processor.worker_memory_mb`.

- **It happens every ten minutes or so.** Then nothing leaks: the limit is below what
  the models in use need (on Windows, and on a Mac, whose graphics chip shares the
  machine's memory, what they use on the graphics side counts too). Set
  `ocr.worker_memory_mb` (or `processor.worker_memory_mb`) a few GB above the "holds X GB"
  of those lines, or `0` for no limit: see [configuration](configuration.md#ocr).
- **The machine still runs out of memory.** Lower the limit, or run fewer models or
  OCR jobs at once (`ocr.concurrency`, `processor.max_sessions`).
- **`did not leave in time: killing it`** after such a line: the process was stuck
  and was ended; the next one starts as usual. `it was to be replaced and had read all
  its volumes, but did not close ... in time` is the same, one step earlier.
- **`old OCR worker (pid 1234) has not left 30 s after it was killed`**: the graphics
  driver does not let go of the stopped process. The list of processors goes on saying
  "Replacing OCR worker" and nothing is read there until that process is gone, because a
  second one beside it could fill the card. Other processors go on with the queue, except
  for the volumes that machine holds where the queue runs
  [by volume](ocr-internals.md#by-volume): those wait for it. If the process does not go
  by itself, restart the machine. Those volumes are also let go when the machine
  disconnects, is paused by its owner or has its OCR turned off.

## "OCR does not start" at a processor

```text
This processor's OCR does not start; trying again in 5s
This processor's OCR cannot start, and will not by itself: install mokuro-bunko again on this machine, or update it. Trying again in 5 min
```

The processor is connected, but the process that reads the volumes
(`mokuro-bunko ocr-worker`) does not start. The library's list of processors shows
"OCR does not start" with the reason, and so does `mokuro-bunko processor status` on the
machine itself. The library sends it no work meanwhile, and no volume fails for it.

- The lines before it in the processor's log say why. `mokuro-bunko doctor` on that
  machine checks the OCR backend and the libraries it needs.
- **`cannot start, and will not by itself`**: the program file is missing, may not be
  run, or does not know the command (an incomplete or mixed install). Install
  mokuro-bunko again.
- The wait goes on when the connection to the library drops meanwhile. To try at once,
  restart the processor.
- Once it starts, the processor registers again and takes work. Nothing needs to be
  restarted.

## "This server's OCR worker stopped unexpectedly"

OCR on this machine runs in a process of its own, which the server starts with
its OCR and whenever there is a volume or a benchmark to run (on Linux it shows
as `bunko-ocr` in `ps` and `top`) and which exits a minute after the last one. If it crashes, the
server log says

```text
This server's OCR worker stopped unexpectedly (exit status 1): 1 session(s) end as a crash, 0 session(s) end blame-free
```

(the numbers count OCR sessions, not volumes; `signal 9`, `signal 11`, ... in
place of the exit status for a signal; `; still exiting 2 s on, it was killed to be
reaped` when its process took longer to go, as a GPU driver's teardown can),
usually after the worker's own last lines,
which the server log shows with their own level and target (a panic or a native
library's message shows as a warning starting `OCR worker:`). The server keeps
running. The crash counts against the volume the worker was reading: it is
listed under **Failed** on the Queue page with `this server's OCR worker stopped
unexpectedly (...)` and retried with the usual backoff, and the other volumes it
held go back to the queue. Two sessions in a row that end so without finishing a
volume stop that generation on this server until the next scan. The next volume
starts a new worker. A volume that crashes it every time points at the pack, the
driver or the GPU: run `mokuro-bunko doctor`, and see the sections above.

A session whose models were still loading when the worker died had read no
volume: its volumes go back to the queue unrecorded and its generation waits
before it tries again (longer each time it happens again). The same holds when
the server killed the worker itself (`This server's OCR worker was killed (<why>)`):
it does so when the worker breaks the protocol, stops reading its input, does
not leave in time or a cancelled session never ends, and only that last session,
if it was reading, is counted as a crash. The volumes the other sessions were
reading are not retried before the next scan (the next library walk, or an
upload).

On a processor the lines say `This processor's OCR worker`, in the processor's log.
There a worker that dies while it reads makes the processor disconnect and connect
again: the library takes the volumes back and blames none of them.

- **`This server's OCR worker stopped while idle (...)`**: it crashed with
  nothing to do; no volume is affected.
- **`This server's OCR worker did not start: <why> (<how it ended>)`**: it never
  got as far as saying what it can run (it crashed while it opened the backend, the
  configuration could not be read, or `it is version X and this server Y
  (restart the server)` after the executable was replaced under a running
  server). `<why>` is what it said, or else its last warning or error; `<how it
  ended>` is its `exit status` or the `signal` that ended it (`signal 9` is often
  the out-of-memory killer, `signal 11` a crash in a native library). No volume
  is blamed: the volumes that waited go back to the queue
  and their generation waits before it tries again. If the first worker fails
  to start when this server's OCR starts (with the server, or when OCR on this
  machine is turned on or restarted), the log says `could not start this
  server's OCR: <why>; trying again in 30 s while OCR on this machine is on`,
  and it is retried after 30 s, 2 min, 10 min, then every 30 min.

## A processor connects but never does any work

Almost always a proxy between the processor and the library that does not
pass the WebSocket upgrade for `/_processor/<id>/socket`, or buffers or
limits the result uploads. The processor registers (a plain `POST`), but the
socket never opens or keeps dropping. Add the `Upgrade` / `Connection`
headers and long timeouts for `/_processor/` (nginx), turn off request
buffering and the body size limit there; Caddy needs nothing for the
socket. See
[Remote OCR processors behind a proxy](deployment.md#remote-ocr-processors-behind-a-proxy),
or point the processor at an address that reaches the library directly.
An old copy of `deploy/nginx.conf.example` from 0.5 has a `/_processor/`
block that breaks WebSockets.

Also check:

- `MOKURO_NGINX_ACCEL=1` is set only where nginx really serves downloads.
  Without it every archive download comes back empty, and the processor
  gives the volumes back.
- The processor can run what the library asks for: a processor is only
  offered rows it can run (a forced `fp16`, say, is not given to a CPU-only
  machine). Without a backend pack in its own storage it can run no
  hayai-nova or paddle-manga row at all; `processor setup` shows
  `engines: ...` for the machine, and see
  ["No backend pack installed"](#no-backend-pack-installed).
- The admin panel's Processors card shows each processor's state (connected,
  offline, installing, paused, version mismatch, unable to start), "held until
  … — downloads failing" while its archive downloads keep failing, and the
  last 20 refused processor logins.

## A processor is refused at registration

- **"this server speaks protocol 3, not 2"** (or "this library speaks
  protocol [3]" on the processor): the processor and the library run
  different releases, typically a 0.5.2 processor against a 0.7 library.
  Update both to 0.7 (see
  [Updating a library and its processors](deployment.md#updating-a-library-and-its-processors)).
- **Login refused**: the account does not exist, has the wrong password, is
  disabled, or does not have the `processor` role. The Processors card lists
  refused logins with the username tried, except for an account without the
  `processor` role (the processor gets HTTP 403 "Processor access required").
  The processor exits with a non-zero status.
- **"another processor is running on …"**: two processors share one
  `processor.storage`; give each its own.
- **The lite build cannot run a processor**: `processor` needs a full build.

## `processor status` says "never connected"

In the first seconds after the processor starts this is normal: the status
file catches up a few seconds after the connection. Ask again a little
later. If it stays, the processor's own log says why:
`<processor storage>/logs/server.log`, or its console output (see
[Where the logs are](#where-the-logs-are)).

## On the library, a processor delivers bad results

Results the library refused are in the admin panel's audit log as
`ocr_sidecar_rejected` with the processor's account as the actor, and the
library database records which machine wrote each sidecar the scheduler
installed (see
[configuration](configuration.md#audit-log) and
[OCR internals](ocr-internals.md#who-wrote-each-sidecar)). A machine that
corrupts its downloads in memory (unstable RAM, an overclock or XMP profile,
overheating) can corrupt the OCR it sends too: run a memory test before
trusting it as a processor.

## Which machine gets which volume?

With several machines, each volume goes to the machine predicted to finish it
first, so a slower machine may leave a volume for a faster one (for at most
15 seconds past when that machine was expected to take it). The Processors
card and the queue page's detailed level show each machine's speeds; see
[OCR internals](ocr-internals.md#earliest-finish-scheduling).

## Updates

- **No Update button, only a notice.** The install is not one the server may
  replace: Docker (pull the new image), the system service of a root
  `install.sh --systemd` (re-run `install.sh`) or a distro package. A copy installed by
  `install.sh` as a user, the Windows zip or `install.ps1` has the button.
- **"signature does not verify" / checksum errors.** The download was
  tampered with or truncated, or `update.manifest_url` points at a mirror
  signed with another key. Nothing is installed; try again, and check the URL.
- **Checks do nothing.** `update.check` may be `false`; **Check now** still
  works. The server needs outbound HTTPS to GitHub.
- On Windows the tray and `run.bat` restart the server after an update. A
  `mokuro-bunko-cli.exe serve` started by hand restarts as a new process, so
  the prompt returns while the server keeps running: check it is down before
  starting it again.
- **Automatic update "waiting" for a long time.** It installs only when no OCR
  volume is in flight anywhere (on this server and on remote processors) and no
  upload is running; new OCR work and benchmarks are held meanwhile. Then it
  waits up to 90 s more for this server's OCR worker to exit (it does a minute
  after its last volume) before it switches the backend pack; no worker starts
  during the switch. A worker still running after that keeps the pack: nothing
  is switched and the update is tried again later ("the OCR worker was
  still running after 90 s"). A processor that updates itself waits for its own
  OCR worker in the same way. The admin panel's Updates card and the server log
  say what it waits for. Turning `update.auto` off releases the hold. **Update
  now** holds new OCR work the same way while it downloads and switches, and
  lets it go again when it fails.
- **"The update to X was rolled back: <reason>".** "its OCR backend failed to
  load on this machine": X's backend did not load after the switch, so the
  previous release and its pack came back. "after installing it, this machine
  still started <version>": nothing was rolled back; a launcher, shortcut or
  service started an older copy of the program. Either way X is not tried again automatically (`<storage>/.update-blocked.json`); fix the cause
  shown (often a `MOKURO_TORCH_PACK` pinning another release's pack, a driver, a
  missing host library), then install it by hand. A newer release clears the block.
- **"The automatic update to X needs you".** Only you can fix it: the message
  says how (a newer NVIDIA driver, free disk space, a signature that does not
  verify, a Docker or package-managed install). It is tried again later anyway.
- **A processor "cannot follow its library".** The library runs an older version
  than the processor; processors never downgrade. Update the library.

## Port already in use

`doctor` reports it. Either another instance of the server is running, or
another app owns the port. Change `server.port` in the config, or stop the
other process.

## Server health at a glance

`GET /api/health` includes an `ocr` section:

```json
"ocr": {"backend": "cuda", "worker_alive": true, "pending": 0, "failed": 0, "queued_jobs": 0}
```

`pending` is the number of volumes without a primary sidecar (`<Volume>.mokuro`), as
in 0.5; `queued_jobs` counts the OCR jobs waiting, one per volume and generation
(a volume owed two layers counts twice). `worker_alive: false` means the OCR
scheduler has stopped or did not answer within 2 seconds (`queued_jobs` is
then null); if it stays false, restart the server and check `server.log`. With
`ocr.backend: skip` the section reads like `{"backend": "skip",
"worker_alive": true, "pending": null, "failed": 0, "queued_jobs": 0}`: this
server runs no OCR itself, but its scheduler still hands work to remote
processors. A lite build reports its configured backend (default `auto`) with
normal counts. `mokuro-bunko healthcheck` exits 0 when the local server
answers (what the Docker health check runs).

## Windows install issues

`install.ps1` prints each step and its failure; re-running it updates in
place and keeps your data, stopping a running copy first (it asks, unless
`-NonInteractive`). Re-run a portable install with `-Portable`: without it the
server switches from `data\` to `%LOCALAPPDATA%\mokuro-bunko`. If SmartScreen blocks the executable,
choose "More info" then "Run anyway": the binaries are not Authenticode
signed. `doctor.bat` or `mokuro-bunko-cli.exe doctor` checks the
installation (in a terminal use `mokuro-bunko-cli.exe`: `mokuro-bunko.exe` is
the app, with no console window). For NVIDIA GPUs see
[setup-windows-nvidia-ocr.md](setup-windows-nvidia-ocr.md).

## The first-run setup page will not open from another machine

The setup page opens without a code only from the server machine itself
(`http://localhost:<port>/setup`). From another machine, or under Docker
bridge networking, it asks for the one-time setup code the server printed in
its log at startup (a line beginning `First run:`; `docker logs <container>`,
or the container's log on Unraid). Every start makes a new code, so take the
one from the latest start (after many wrong codes from the network the server
also logs a replacement code: take the newest). After five wrong codes the page
says to wait a little. Or run `mokuro-bunko admin add-user NAME --role admin` on the server
(in Docker: `docker exec -it <container> mokuro-bunko admin add-user NAME --role admin`).
