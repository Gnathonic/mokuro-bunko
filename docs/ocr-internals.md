# OCR internals

How mokuro-bunko's OCR works underneath: generations, queue order, the
processor model, scheduling, benchmarks and the precision policy. For what
you can set and when, see the [OCR section of the configuration
reference](configuration.md#ocr); this page explains why those settings do
what they do. The design documents it summarises are in
[`docs/rust-port/`](rust-port/) (`ARCHITECTURE.md`, `OCR-WORKER.md`,
`PROTOCOL.md`, `MODELS.md`).

## The moving parts

| Part | Where it runs | What it does |
|---|---|---|
| Scheduler | the server process (all builds) | One actor that owns every piece of OCR state: it keeps an index of what is owed, claims `(volume, generation)` jobs for each lane, collects sidecars, records failures. Its state is mutated one message at a time, with no locks around scheduling. |
| Processor | this server's OCR worker (full build, "local": a process of its own, `mokuro-bunko ocr-worker`, that the server starts) or another machine (`mokuro-bunko processor serve`) | Receives open-session and volume operations, runs the OCR pipeline, answers with events and the finished sidecar. The local processor is the same code as a remote one, wired to the server over the worker's standard input and output, and the scheduler treats it as a machine named `local`. The worker starts with the server's OCR and whenever there is a volume or a benchmark to run, and exits a minute after the last one, returning its memory, GPU memory included; the server process itself never loads an OCR backend, a model or a GPU runtime. |
| Engines | inside a processor (full build only) | `hayai-nova` and `paddle-manga` on libtorch (the backend pack `install-ocr` installs), `nar-small` and `charspot-small` on libtorch on a card that has a package for them and on ONNX Runtime on the CPU elsewhere, the `animetext-blocks` detector likewise (its `detect` stage follows the engine's card), `ppocr-manga` and the line detectors on ONNX Runtime on the CPU, plus the layout step that turns reads into the sidecar. |

The lite build has no engines: `ocr.local_processing` is forced off, the
queue holds with "no processor" until a remote processor connects, and the
server never links ONNX Runtime or loads libtorch. OCR inference runs on dedicated OS threads,
never on the async server's workers.

## Generations

A generation is `(engine, detector, patch budget, precision mode, pools)`
plus a name. The unit of queued work is `(volume, generation)`, never
`(volume, engine)`: two rows may share an engine and must never share a file
name, a failure record or a turn in the queue.

Three things are **derived** from a row and never stored, so a rename moves
them together: the sidecar file name (`<Volume>.mokuro` for the primary row,
`<Volume>.<name>.mokuro` otherwise), the row's road through the pipeline (and
therefore which stage keys its `pools` may use), and the detector actually
used (an engine that brings its own always uses it).

The `id` (`g-1`, `g-2`, …) is minted once and keys the internal state: the
in-flight set, the round-robin cursor, the congestion history, benchmark
results and per-processor profile entries (workspace directories are per
session and claim). A rename therefore costs only the file name. What is
*pending* is decided by which sidecar files exist, which is why a rename
re-OCRs under the new name: nothing is renamed on disk.

**Why names follow the reader's grammar.** The name is a file-name postfix
that readers parse (`^[a-z0-9-]{1,32}$` after the last dot, lowercased). A
postfix outside that grammar would be treated as an orphan by every reader,
silently. The server enforces the same grammar at config load and in the
admin API (and also requires a letter or digit first), so such a name is
refused instead. It also refuses `original`, `gcv`, `updated-ocr` and any
name starting with `tr-`, which readers give their own meaning.

**Why exactly one primary.** The bare `<Volume>.mokuro` is the only source of
a downloaded volume's character counts and page character counts, and of the
`volume_uuid` every other layer inherits. Without it the volume is indexed
as image-only. Layers still get a stable id (the fallback chain below), so a
volume missing its primary is owed every row it lacks, and layers may run
before or alongside the primary: different rows of one volume can run at
once on different slots or machines, and only the same `(volume, row)` job
is never claimed twice. Layers are withheld only when the primary names
pages the archive lacks (see Incomplete archives).

**A re-OCR keeps the volume's id.** Readers key progress and stats by
`volume_uuid` and keep their local id when they take a volume's new OCR, so a
primary the server makes again must name the volume as before. The id is
remembered per archive in the database (`volume_identities`): written whenever
the metadata pass compiles a volume from its `.mokuro`, and when a primary is
deleted or moved away over WebDAV. Every sidecar is stamped, in order, with
the primary's id on disk, else the remembered one, else a layer's, else a
deterministic uuid of `"<Series>/<Volume>"`. The memory goes with the
archive's sidecars: deleting the `.cbz` forgets it, so a new upload under
that name starts fresh; a PUT over the `.cbz` leaves them, so the id
survives; a folder move carries it along.

**What cancels a job.** Each job carries the frozen row it was claimed with,
so a rename or a `primary` flip only changes where the *next* job's file
lands. Among settings changes, a job is cancelled only when its row is
removed, disabled or retired, or when a field that reaches its pipeline
changes (engine, effective detector, patch budget where the engine has one).
Jobs are also cancelled when their archive is replaced or removed over
WebDAV, and when a benchmark pre-empts the machine they run on. Every
cancellation is recorded as a cancellation, never as a failure of the volume.
Pool and device changes never cancel.

**Failures** are recorded per `(volume, generation)` in `.ocr-failures.json`
(the primary row keyed by the bare relative path, other rows suffixed with
their name) and retried after `poll_interval × 4^(attempts−1)`, capped at one
hour. Replacing the archive (a newer mtime) clears the record. A generation
that will not start on a machine (a missing model, a backend pack that does not load) is
backed off the same way per `(row, machine)`, without blaming any volume.

**Incomplete archives.** The metadata compiler cross-checks every `.mokuro`
against its archive (`matched_page_count` in `series.json`). A volume known
to be short of pages gets its primary sidecar and no further layers: every
layer would have the same holes. It is not a failure (no record, no backoff),
and a replaced, complete archive is picked up normally.

**Old and removed engines.** A row on the removed `mokuro` engine is
*retired*: it never runs but keeps its name reserved, and when it was the
primary a `hayai-nova` primary takes over. Bare `<Volume>.mokuro` files that
were not made by a composed engine have no `ocr_engine` block and are the
`mokuro-legacy` recipe; they count as complete, and are replaced only by the
optional generation upgrade (below).

### The generation upgrade

With `ocr.upgrade.enabled`, the scheduler compares each volume's primary
sidecar's **recipe** (engine, effective detector, and the patch budget for
engines that use one) with the primary row's; model weights are not
compared, so older weights count as current. The sidecar is outdated when the
recipes differ and its family is in `ocr.upgrade.replace`, or when it is the
primary's own recipe at a lower `ocr_engine.revision` than the engine's
(absent = 1), listed or not. An outdated volume is either swapped directly
(another layer holds the target recipe made from the current archive, and
its seal proves Bunko wrote it) or gets an upgrade job queued at the primary
generation's place (see Queue order). A volume with missing pages is skipped. A change nobody marked
is not a reason to skip: the bare file is model output, replaced even if a
person changed it. A file a reader marked EDITED (an `edited` block) is never
replaced nor swapped in; when its recipe is outdated, the new OCR is written
beside it as `<Volume>.<primary generation>.mokuro`, sealed. The swap runs
under the per-path write lock shared with WebDAV: the new bytes replace the
bare file atomically, so there is never a moment without a primary, and no
copy of the old file is kept (on a cloud library the old file goes to the
provider's trash, or its version history). The old file's `ocr_sidecars`
row is dropped, the new file gets its own, and an `ocr_sidecar_upgraded`
audit event is written; `volume_uuid` is preserved. Layers 0.7.0-beta.3 kept
of replaced files (stamped `ocr_engine.upgraded_from_primary`) are removed at
startup (from the audit's `kept_as`) and at the census, once the volume's
bare file has the primary's recipe.

## Queue order

The queue ranks the enabled rows in the **run order**: each lane takes the
pending job from the highest row it can run. The run order is the list order,
except under an active named preset (`ocr.preset`, a legacy id included) whose
list still holds it and whose every runnable layer has a measured rate: those
layers rank fastest first by the library's combined rate, a tie keeping the list
order, with no place kept for the primary (`ocr::sched::run_order`,
`presets::effective_order_from`). A machine's rate of a row is the one the preset
panel shows (`Scheduler::machine_speeds`, which `preset_speeds` renders): its
positive benchmark where the profile still accepts it for the row's recipe and
precision (`Profiles::row_for`), else its measured processing rate; on this server
the congestion history and `.ocr-bench.json` come first, as they do for the panel.
A processor that is not connected counts with what its profile last recorded.
Rates are summed unrounded over machines in name order, each once.
The scheduler keeps one snapshot of these rates, decides the order again at most once
per message (after a kept benchmark, a finished volume (on this server, once its
result is installed and its congestion record written), a processor change, a
processor's placement saved or new settings) before lanes take work, and the admin
panel reads the same snapshot and the order in force. An order in force is kept while
no layer is more than a tenth faster than the one just ahead of it; only then are all
of them sorted again, strictly fastest first (a tie keeping the list order), and so
they are at startup and after a settings or preset change. A processor's placement
saved only marks the order to be decided again, with the same tenth. A session on a
row that an earlier one now outranks takes none of its own row's work from then on
once the machine could take one of those earlier jobs now: one the claim would offer
it (same eligibility as a claim: offered, not stopped or backing off, measured, not
skipped, not handed back by this machine), that it may retry and whose pages it is
known to read. Then it drains with what it holds; otherwise it carries on (a read
still pending or unknown never holds it). Nothing in the configuration is rewritten. Files keep
the list order: sidecar names, manifests, the volume id, the owed-rows views and
the series queue put the primary first, then the list. A reorder offers
different jobs next; it cancels nothing and keeps claims, volume owners, series
cursors, attempts and backoffs. In Custom, rearranging the rows is how priority
is expressed. A lane still takes a lower row's job when it
cannot take the higher one there: that row is held, stopped, backed off,
not yet benchmarked or not offered on the machine, its engine's device is
already busy with another lane, or earliest-finish scheduling leaves the job
for a faster lane.

Each row's jobs come in two groups: its **missing files** first, then its
**upgrades**. An upgrade replaces OCR the volume already has: an outdated main
`.mokuro` replaced by the primary's recipe, or a layer Bunko wrote at an older
engine revision. A row's upgrades run before the next row's missing files, so
each generation's upgrades run at that generation's place in the run order. A
volume with no OCR still beats one with old OCR. A session on a row drains
when a job of an earlier row appears, missing file or upgrade, unless that job
is left for a faster lane or this machine gave it back.

Within a row the queue is a **round-robin across series**: each series' first
pending volume, then each series' second, and so on, so one long series
cannot hold up the rest. Each group (a row's missing files, a row's upgrades) keeps its own cursor on
the series it served last
and continues from the next series in name order (the cursor is in memory
only and starts over after a restart). Volumes within a series run in
natural order: numbers compare as numbers (full-width digits included,
`第2.5巻` between `第2巻` and `第3巻`), and kanji numerals count as numbers
where a number stands (after `第`, before `巻`/`話`/`章`/`集`, or on their own)
but not inside a word (`一番くじ`). A volume waiting out a failure backoff
holds no turn. Archive dates play no part.

The queue page lists pending work in exactly this order: it shows the
scheduler's own queue rather than sorting the library a second time. Its run
order line names the generations in run order and says why (`run_order` of the
status: `configured`, `waiting` for every layer to be measured, or `measured`). The
scheduler keeps an in-memory index of what is owed: a full re-walk of the
library every `poll_interval`, kept current in between by WebDAV
arrival/removal hooks and the library watcher, and re-checked at every claim.

### By volume

With `ocr.queue_order: volume` (the default on a MEGA library) the same order
is regrouped by volume: each volume's jobs stay together, in the row order
above, and volumes come in the order of their first job. The lane that takes
a volume's first job **owns** the volume: its other jobs are offered to that
lane alone while its machine is connected, unpaused and able to run them (the
row not refused, stopped or backed off there, the job not given back by it).
A job the owner cannot run is open to every machine; the machine that takes
it becomes the volume's next holder, and the rest of what the owner cannot
run goes to that machine's lane alone (a third machine gets only what
neither can run). When the owner lets the volume go, the next holder owns
it. A volume nobody owns
starts at its first remaining job; its later jobs wait while some connected
machine can run that first one, so a machine lacking the first row's engine
cannot start the volume halfway. Owned volumes come first in the queue, then
volumes whose owner left (a disconnect, a pause, a restart), then the rest.

An owner (or holder) lets its volume go when it has nothing of it left to
run that no earlier holder takes, when its machine leaves, or after 10
minutes without a claim of the volume while able to run one; time spent held (a storage hold, an update, a benchmark) or
waiting for its own autobench does not count. The earliest-finish walk and
the warm-session rule apply only to volumes nobody owns, and a lane that owns
a volume with jobs left is not counted on for other work. The ETA plan keeps
a volume's jobs on the lane that runs it.

The point is the archive: one download per volume per machine. This server's
own OCR on a cloud library keeps the volume's spooled archive pinned on the
owner from its first job to its last; a processor is told `keep_archive` with
each claim that more of the volume follows on it, and keeps its copy (see
Remote processors). Switching to by volume while claims are in flight makes
each claim's machine the holder of its volume, so the volume is not split. The cost is throughput: a session runs one row, so a
machine loads models for every job of a volume, and it takes no volume ahead
of the one it runs.

## The page pipeline

Every engine reads a page through **stages**, each with a pool of its own
size and a bounded queue between every pair. A pipeline belongs to a
[session](#sessions), not to a volume; this is not the same thing as
`ocr.concurrency`, which runs several sessions side by side.

| Road | Rows | Stages |
|------|------|--------|
| `reconciled` | `hayai-nova` / `paddle-manga` (read the `ppocr-manga` detector's lines) | `detect` (CPU) → `engine` (card or CPU) → `post` (CPU) |
| `line` | the `ppocr-manga` engine | `detect` (CPU) → `layout` (CPU) |

On the reconciled road, `detect` does the boxing, the CTC read and the
crops, and `post` does layout and the raw dump. The `engine` stage also
merges the two reads and, for `paddle-manga`, cuts and reads the wider
second-read crops, so some image work runs there. On the line road the CTC
read runs in `detect` with the boxing.
Pages come out in page order, and a failure in any stage surfaces at that
page. A row's `pools` (`stage_workers`, `queue_capacity`, `stage_device`) set
the widths, depths and placement; leaving them empty derives everything from
the host. An engine stage on a card holds one loaded model: 1 thread by
default (2 for `hayai-nova` on a bf16-native card in a host with 16+
physical cores), up to 8 when set, all sharing that model. On the CPU the
engine stage of `hayai-nova` and `paddle-manga` is always one worker, whose
recognizer uses the host's physical cores minus one (or its performance
cores) split across jobs. `charspot-small` and `nar-small` read one block a
call, so on the CPU their engine stage is a pool instead: many workers over
one loaded model of one thread each, taking the job's physical cores in
proportion to what a page costs it next to the detect stage (about 15 of 24
for `nar-small`, 7 of 24 for `charspot-small`; a core counts once, SMT
threads aside), the detect stage sized to the rest of that default split.
On a card, the engine stage of `nar-small` and `charspot-small` is like any
other recognizer's: one loaded model, a page's blocks read in one call (split
into the package's batches, at most 64 blocks, or 8 on a card with less than
4 GB). `charspot-small` reads at fp32 with the same text as the CPU pool;
`nar-small` reads at fp32 with the same text, or at fp16 (every auto precision
mode on a card that has nar's fp16 package; see
[Precision modes](#precision-modes)). Where it cannot run on the card (no
backend pack, a development pack without text-box reading, no package for that card, its
host files missing with downloads off, a failed load) it falls back to the
CPU pool and logs why. A `charspot-small` block with more than 1,024
characters, more than its second graph reads at once, is read on the CPU
alone (its ONNX file is fetched then if it is not here) and logged.
The other stages get pools sized from the host. Widths and queue depths only
change speed. Moving the engine to another device can change the sidecar:
under an automatic precision mode, a device without native bf16 can resolve
to a different precision (see [Precision modes](#precision-modes)).

A queue that sits **empty** means the stage after it is starved (widen the
stage that fills it); one that sits **full** means the stage that fills it is
blocked (widen the stage that drains it). The *detailed* queue page shows
that reading live for each running lane. The admin panel's *Pools and
congestion* > *Congestion details* shows it per row and machine, averaged
over that machine's last 5 uncontended runs of the row (this server's in
`.ocr-congestion.json`, a processor's in its profile, keyed by the row's
`id`).

## Devices

A device id is `cpu` or `gpu:<n>`, the same spelling whatever the vendor
(CUDA or ROCm, through the installed backend pack, is behind it). An
absent key is `auto`: card 0 when there is one, else the CPU. A processor
reports the devices it really has when it registers, and the admin panel
offers only those. Only a stage holding a model takes a device, and the
PP-OCRv6 pair accepts only `cpu`. With `ocr.concurrency` above one, a slot
opening a session prefers a row whose engine device has no session on it
yet, so two rows on two cards run side by side.

## Sessions

A processor opens one **session** per row and slot: it loads the models once
and then reads volume after volume through them, so the pipeline never drains
at a volume boundary. The library keeps at most two volumes submitted but
unfinished per session. When an earlier row gains work, the session stops
taking volumes, finishes what it accepted and closes. By volume a session
takes another volume only when the lane's next job is of the same row, so
most sessions run one volume: the lane then opens a session for the row of
the volume's next job. A settings change
stops only the sessions whose recipe changed, and their volumes go back
unrecorded. When a session dies, the oldest unfinished volume is recorded as
a failure and the rest go back untouched. On this server a crash of its OCR
worker is such a death for every session it ran that was ready, and the server
goes on: the next volume starts a new worker. A worker that never got as far as
starting blames no volume; that row only waits before it is tried again. The
same goes for a session whose models were still loading when the worker died,
and for one that was not the reason the server killed its worker. When a
session ends, the processor (this server's worker or a remote one) hands the
C heap's free pages back to the system (on Linux, whose full build uses
glibc). (`ocr.sessions` is accepted for old configs and ignored.)

## Precision modes

A row carries ONE precision mode (`precision` on the row), the same for every
machine: `auto-accuracy` (the default), `auto-balanced`, `auto-speed`, or a
forced `fp32` / `bf16` / `fp16`. `ppocr-manga` fixes its own and ignores it.

- **Support is probed, never listed.** A device reports the formats it
  computes in (the backend pack's report): fp32 always; a GPU adds fp16 and
  bf16; the CPU adds bf16 only with AVX512-BF16. A format also needs a
  compiled package for the device (packages exist in fp32, bf16 and fp16 for
  the GPUs, no bf16 for Turing; the CPU has fp32 everywhere and bf16 only for
  hayai-nova on Linux x86_64); one without is not supported there. The
  automatic modes take bf16 only where the hardware runs it natively (NVIDIA
  Ampere and newer, AMD RDNA3/4), so RDNA2 and the CPU use bf16 only when a
  row forces it (on RDNA2, `auto-speed` may still pick fp16).
- `auto-accuracy` takes the first candidate the machine supports (fixed, no
  benchmark). `auto-balanced` and `auto-speed` take the machine's benchmark
  pick: each machine benchmarks the row automatically before its first
  volume, and again when the mode or its candidates change, and keeps the
  fastest; within 5% of the fastest the earlier (more accurate) candidate
  wins.
- A forced mode runs only on machines that support it; every other machine is
  *not eligible* and is never offered the row. A row that no connected
  machine can run is **held**, and the admin card, the queue page (admins)
  and `.mokuro-queue.json` (jobs in state `held`) say so.
- `nar-small` has fp32 and fp16 only (no bf16; a row asking for bf16 is a
  row error). Its candidates are fp16 then fp32 in every auto mode, so it
  reads at fp16 on a card with its fp16 package and at fp32 on the CPU;
  `auto-balanced` and `auto-speed` still benchmark the two and keep fp32 only
  if it is more than 5% faster. fp16 runs on a card only: a forced `fp16`
  makes CPU-only machines not eligible.
- `hayai-nova`, `paddle-manga` and `nar-small` sidecars record the resolved
  precision in `ocr_engine.precision`; `ppocr-manga` sidecars (and older
  sidecars) have no precision key. The precision is not
  part of what decides a re-read: changing it re-reads nothing.

## Benchmarks

A benchmark answers "should I commit to this row, on this machine?". It
samples real pages from the library (32 by default, spread across series and
volumes), **pre-empts only the machine it is for** (every job there is stopped
through the same cancel-without-failure path a removed row uses, so the
interrupted volumes simply run again later) and runs the row as currently
edited.

The model loads once, one warm-up pass is discarded, then **trials** run
over the same pages. Width trials rebuild only the stage threads; precision
trials (an `auto-balanced`/`auto-speed` row with several candidate formats)
load each format's package in turn, then the winner. The search
follows the pipeline's own verdict rather than sweeping a grid: widen the
stage the numbers name, within its structural ceiling and the host budget;
keep a step that improves pages/s by at least 3% and revert one that does
not; then a narrowing pass keeps a narrower width while throughput holds
within 1%. A benchmark refuses hand-set widths as a starting point: it would
be measuring the hand.

**Timing is by page emissions only**: every page leaving the pipeline is
stamped, the first pages of the first pass are dropped as fill, and the rate
is pages over the time between emissions. Model load and pipeline fill are in
no rate; they are reported once as "first page after X s". A volume estimate
is reading time only (`200 / pages-per-second`), because a session loads once
and then reads every queued volume of that generation.

**The first pass over the sample by a GPU new to the benchmark is not timed.**
A GPU library does one-time work for each input shape it meets (kernel searches
and compiles), so on a fresh card the first pass over a sample of varied page
sizes can be many times slower than every pass after it, and the four warm-up
pages meet only some of those sizes. A candidate with a GPU stage new to the
benchmark run first reads one complete pass over the sample untimed; the sample
repeats unchanged, so by then the card has met every shape that candidate will.
Each GPU stage is keyed by its own device and format or runtime and by the
devices and formats of the stages feeding it, widths aside: a detect stage moved
to the CPU feeds the GPU engine other crops, so that candidate is new, while an
engine moved to the CPU leaves the GPU the detect stage it already warmed, so
that one is not. The measurement is the ordinary feeds after the pass, and so are
the stage and queue figures that pick width targets. The memory figures keep
their own scope: the worker's peak RAM since it started, and the largest VRAM
rise over the whole benchmark, warm-up and losing candidates included. On the
run's first measured trial that pass is the ordinary first feed (one pass, sized
on as before, and counted against the feed cap as before) that can no longer be
the measurement; a later new candidate reads it before its ordinary feed, which
costs one pass at that candidate's speed. Live progress shows the pass as
warming up, with its page count and no rate.

The pass is bounded from its first page (or from its start, when no page comes).
It is in time once the last page the runner announced arrives within the bound,
whatever clean-up follows. A pass that goes wrong otherwise (a volume error, a
failed page, a runtime other than the one asked for, no pages without the bound
having run out) is a failed measurement with the usual consequences, whatever
the candidate's role. Only a bound that ran out with nothing else wrong is a
timeout, and what that means depends on the candidate's role:

- **The candidate in place** is the side a comparison starts from: the run's
  first configuration, the current runner in a placement comparison, the
  preferred (first measured) format in a contest. Its bound is 300 s. Past it,
  nothing can be compared with it: the search stops short with reason
  `not_warm`, and nothing is stored. A smaller sample fits the bound more easily.
- **A challenger** is the other side: a stage moved to another device, a further
  format or runtime. Its bound is three times as long as one pass over the
  sample takes the candidate in place at its measured rate (the sample pages the
  runner announced ÷ that rate), at least 30 s and at most 300 s. Past it, the challenger is **not
  adopted**. It is recorded in the trial list as not measured (`not_adopted`),
  a format at 0 pages/s, never chosen and left out of the run's minimum window;
  the admin page says it did not warm up in time. The candidate in place stays, and the
  search goes on and can finish whole. A challenger that needs many times longer
  for the same pages is either far slower or would cost more to warm than the
  comparison is worth, so the rule errs towards keeping the current choice. The
  periodic refresh of an automatic result looks again later, with warm caches.

A challenger not shown warm never wins, and never leaves the search incomplete.
A candidate with no stage on a GPU is measured as before.

**Evidence.** A processor of this release ends every benchmark with its
`outcome` (`complete` or `incomplete`), the `reason` a search stopped short
(`deadline`, `short_window`, `failed_pages`, `no_rate`, `measurement_failed`,
`not_warm`, `unverified`), each trial's window, failed pages and whether the deadline cut
it, and per phase what it had to try, measured, found unavailable and did not
adopt (`coverage`). The search stops at the first trial that cannot decide: one cut
by the deadline (checked before each load, after each load and before each
trial or refill), one with a failed page, one that could not be shown warm, one with no rate or
a window under 20 s. The trial cap ends it whole. A format counts only when the runner says
it ran that very format, backend included, on the baseline's device; a CPU
placement that loads and then fails is a missing measurement, not an
unavailable candidate. A cancel during the last load is a cancel. The phase
reports (`loading`, `measuring`) are never dropped behind a slow library.

**Trust model.** The processor runs on a machine you control. It reports whether
the search finished and which worker pools it compared. The library checks the
request ID, mode, row, evidence version and result format. It relies on the
processor for the measurements: the processor's tests prove it says `complete`
only for the search it ran, and that it names the runtime that read, not the one
asked for. A format's name means one runtime for the whole benchmark: the runtime
a plain format names on each card is taken once, from the same ranking as the
catalog's formats, and a runner whose plain format names another one (a self-test
that failed meanwhile, here or in another process) ends the search short: the
result is `incomplete` with reason `unverified`, and is not kept. So does a format
contest in which no candidate ran.

What the library checks (`sched/bench_verify.rs`):

- The `request` echo: the benchmark id (with its attempt), mode and row it sent
  that machine.
- The evidence version: exactly the one this library sent
  (`bunko_proto::BENCH_EVIDENCE`). A missing or unsupported evidence version is
  shown as unverified, nothing kept.
- That the search is complete, and that every value it would write into a table
  has the shape of an owner's setting: a stage key of the row, a device id `cpu`
  or `gpu:<n>`, 1 to 64 workers a stage, a known precision mode. This holds for
  the best trial's tables and for `bench_ready`'s placement, which replaces a
  device pin the machine did not honour. These are the checks: the editor's other
  rules (stages that run only on the CPU, for one) are not checked again.
- Size: at most 64 trials, 16 KiB a `bench_ready`, trial or progress report (its
  size is read before anything it says), 64 KiB a `bench_done`, 16 entries a
  table that sets anything. The display-only parts of a report (coverage, window
  figures, the host's device list) are held to those byte limits only.

Then it believes the result. What changes:

- **Worker pins.** A pool changes only where the result names it as searched: to
  the width measured best, or back to `auto` where the derivation won. Every
  other worker pin and every queue pin stays as set.
- **Device fallback.** A device pin is separate: where the machine ran a stage
  elsewhere than pinned (the card had no room), the table takes where it ran,
  with or without a width search, and then the stages the result moved.

A result is stored (`.ocr-bench.json`, the machine's profile) or answers the
autobench only while it is still relevant: the row's recipe is the saved one it
measured, and the machine is the one it measured. The machine is its devices and
its host (processor, card, backend, system, cores), compared when the benchmark is
sent, when it finishes and whenever it is read; a new release on the same machine
is the same machine. A result that measured an unsaved edit of a saved row's
recipe (engine, detector, patch budget, precision mode), or whose row's recipe or
machine changed while it ran, is **superseded**: shown, never stored, never
applied, for good; a save that leaves the recipe as it was supersedes nothing.
Saving the edit afterwards, or the machine going back to what it was, does not
revive it: benchmark again. A superseded automatic benchmark is neither kept nor
failed: the next eligible claim asks again for the row and machine as they are. Each send of a benchmark is an attempt with its own id
(`<bid>-a<n>` once sent again after its processor dropped off): a result counts
only from the attempt that said `bench_ready`, and nothing after a `fatal`
counts. Every read carries `status` (`verified`, `incomplete`, `unverified` or
`superseded`), which the admin page labels by, and `can_apply`, decided then:
verified, not precision-only, the row's recipe unchanged, the machine connected
and the same; the admin page asks the server again when Apply is clicked. Apply
then replaces the machine's whole pool table; an automatic benchmark writes pools
only where the machine has none of its own: pools an earlier automatic full search
wrote (marked by `pools_autobench`) are replaced, and a winner equal to the row's
own settings removes them, so an old automatic choice (a device, widths) is never
left standing. Either way the marker records that search (see Searching again).
At session open a marked table yields to the row's own entries key by key (a
cleared field is no entry, so the marked value applies there), and when the row
sets a concrete device for a stage that the marked table does not name with that
same device, none of the marked widths and queue sizes are used; an
unmarked table (a "Save for") still replaces the row's table whole, and with
`ocr.autobench` off so does a marked one. Every reader of the pair's tables
(session open, refusal and precision checks, the estimate's identity, the admin
payload) goes through that one composition.

**Mixed versions.** The bench op says which evidence the library checks
(`evidence: 2`; version 2 added the untimed first pass above). A processor asked
for an older version says that one: each version's `bench_done` holds everything
an earlier one did. To an older library a processor reports a search that did not
finish as `fatal`, never as a result, so it keeps what it had. An older
processor's `bench_done` carries no evidence, or an older version (version 1: its
search may time a GPU on its first pass): it is shown as unverified with a reason
that says to update the processor, and never stored. That is no failure: the
library asks that processor version for no automatic search (full, precision-only
or a refresh, for any row) until it registers with another version. Settings
already in force that apply to it stay in use; a row without any runs untuned,
and the admin page says its benchmark waits for a processor update (ahead of an
earlier failed attempt, whose retry is not asked of it either). A benchmark
by hand still runs. The mark is about the machine and its version alone, so it
is set whatever became of the row meanwhile (an unsaved edit, a newer saved
recipe); only storing a result and the per-row record of Searching again look
at the recipe. This is remembered in memory, so a restarted server tries once
more. Its quick estimate, which decides nothing, is read at version 1 too, and
its answer already says what that version can give, with a rate or without one
(too few pages in the window, say): the version is marked, a valid estimate is
kept, and no full search follows it. A failed automatic benchmark is asked
for again after 10 minutes, doubling with each failure in a row up to 6 hours, at
once when the settings change or the processor comes back as another machine
(another version or card); after a failed first search the row runs untuned there
meanwhile, and the run statistics that leaves are no benchmark. A failed search of
existing automatic settings leaves them in force, and an unverified answer to one
is not asked again of that processor version (see Searching again). A benchmark by hand always runs when it
reaches the front of its machine's line, and then cancels the work running there,
also when an automatic one ahead of it was holding the machine (a line holds its
machine once, however many benchmarks it runs). An automatic benchmark (the first
or a retry) never cancels anything: it stops new work from starting on its
machine, waits for the volumes already out there to finish, then runs. When that
wait ends, and again before it is sent, it is decided afresh: a paused machine
keeps it waiting until it resumes (nothing failed), and one a fresh decision
would not ask for (the row disabled, automatic benchmarks off, nothing owed, or
another kind or spec) is dropped as superseded, the line moves on, and the next
eligible claim asks for what is owed. The server's
watchdog cancels a benchmark 45 minutes after it was sent (each attempt has its
own); the time spent packing the sample before that, or waiting for a machine's
volumes, is not bounded by it.

Benchmarks **queue**: each request is accepted with its position in its
machine's line and they run one at a time per machine. A row that has never
been saved is benchmarked under a `draft-*` key whose result lives in memory
only. `.ocr-bench.json` keeps the last full benchmark of each saved row on
the library's own hardware; applying it is `pools = best`, and `{}` means
the derivation already wins. Every benchmark of a saved row also writes a
summary (pages/s, startup, host) into that machine's profile; a processor's
full result is kept in memory only.

**Autobench.** With `ocr.autobench` on, a `(row, machine)` pair that has
never been measured is benchmarked before that machine is offered the row's
volumes, and the widths found are stored in that machine's profile
(`processors/<name>.json`, or `processors/@local.json` for the library's own
hardware), never in `config.yaml`. On the library's own hardware a row with
hand-set pools is not width-tuned; it still gets a precision-only autobench
when its mode needs a precision pick. A pair whose benchmark cannot be had
(failed, or a search that did not finish) runs untuned rather than never. Until a pair is measured, the machine's claims
pass over that row's volumes without reading the library for them, so a
processor waiting for its benchmarks costs a large queue nothing. A processor
that drops off keeps its queued autobench runs for 10 minutes: back with the
same host and catalog, it carries on where it was, with the sample already
packed, and no benchmark is asked for again. Back changed, or later, it is
measured afresh. While a run waits for its machine, the benchmark API shows it
as queued (`waiting_for_machine`) and cancels it, and a server that stops ends
every such run and removes its sample.

**Searching again.** Automatic settings are not trusted forever. What the rules
judge is the record of the automatic full search that last decided them, kept in
the `pools_autobench` object beside them: `evidence` (the benchmark evidence it
was checked against), `lanes` (`ocr.concurrency` here, `max_sessions` on a
processor) and `at` (epoch seconds). Only an automatic full search that stored,
replaced or cleared the automatic settings writes it, in the same profile write.
A benchmark by hand and a precision-only one never touch it, and precision
clean-up, which deletes the `bench` summary, leaves it. A verified benchmark by
hand on a row with no marked settings still counts as searched, as before. Marked
settings with no record (every profile written before it was kept) read as the
oldest evidence. With `ocr.autobench` on, for a pair whose settings are marked
and not hand-set on this server, the automatic full search is owed again
(`autobench_kind` says `full`):
- *Lanes changed.* Owed like a first benchmark (a quick estimate first where the
  processor offers one). Meanwhile the marked widths and queue sizes are left out
  at session open and in the admin payload, so the row's own tables apply, the
  derived widths and anything the owner set. The device choice stays.
- *Older evidence* (a recorded `evidence` below the server's, or none). Owed once.
  The settings stay in force until a verified result replaces them.
- *Older than 30 days.* Asked for only by the idle follow-up, not by a claim. The
  machine must be idle as the quick estimate's follow-up reads it (not held, its
  benchmark line empty, no claim out, every lane found no work), the library's
  first walk must have finished, and no row there may owe a search or be backing
  off from one. The ask writes `refresh_not_before` (a day ahead) on the profile
  row, so a refresh is asked at most once a day, across restarts too. A verified
  result clears it.

Whatever the reason, after an unverified answer to a search asked again, the
profile row records `evidence_asked: {evidence, version}`, and nothing more is
asked again of that processor version at that evidence version. An answer at
older evidence than the server's (any benchmark, asked again or not) also makes the
server remember, in memory, that the machine's processor version cannot give it:
no automatic search of any kind is asked of that version until it registers with
another one (see Mixed versions). Both records answer the same question for the same
pair of versions; the profile's outlives a restart. A completed ask
counts as asked only while the machine keeps the lanes and processor version it
had then, so a later reason (a lane change during a long scan) is asked for. From
there each is the ordinary automatic full search: the same queue, hold, watchdog,
backoff, pause and update behaviour. The admin page and the log name the reason
(`search_reason`: `lanes`, `evidence` or `refresh`), also in the all-machines
view.

**First estimate.** A processor that lists `quick` in `HostInfo.bench_modes`
(remote register, worker hello and this server's own OCR all carry it) gets the
pair's first autobench as a quick run: `BenchOp.mode: "quick"` with the row as
that machine runs it now (`row_spec`: its pools, devices and precision pick),
not the saved row the full search starts from. The processor opens one runner
with exactly that spec, runs the same sample, warm-up and fill discard as a
trial, and measures one window across its feeds (`bunko_sched::quick`): an
estimate once the window covers 5 s and 16 pages and its two halves' rates
agree within 3%, else it keeps feeding up to the ordinary 20 s window, and past
it there is none (`unstable`, `sparse`, `short_window`, `failed_pages`,
`unverified`, `deadline`). The first estimate is an average over a few seconds
of real work; a pause during those seconds lowers it; it is replaced by the full
search's result after the first volume. It tends to read somewhat higher than
the tuned result, and the very first volume of a model on a machine can run much
slower than later ones while the GPU library chooses its algorithms. The estimate is the average in-feed
rate over the window: in-feed intervals over in-feed seconds, with a pause
inside a feed simply part of that average. The pause between two passes over
the sample (the last page of one feed to the first of the next: a feed
boundary) is no part of the measurement: it is left out of the time and
interval count of its half in the stability test and out of the rate; only the
clock limits (5 s, 20 s, the silence cutoff) count it. Archive edges inside one
feed, where volumes overlap, are no boundary. Stability is the two halves
agreeing within 3%, at least 16 pages after the fill, no failed page and the
clock limits; there is no other test of the window's shape.
The first verdict reached is final, with the pages it was made on: pages a
runner still lets out as the feed stops cannot extend that prefix, though a
failed page or a runtime change still means no estimate. Past the 20 s limit
the verdict, and what `measured` reports, rest on the pages up to the last one
inside the limit, whichever way the run stops (the watcher, a page past it, the
feed's end), and so does the reason (their own span, not the limit's). A page a
runner lets out after its feed was stopped is in no window and no progress. The 20 s limit runs
from the first page after the fill whether or not another page comes: a watcher
stops the feed at it, and a refill past it starts nothing. A runtime that fails
over during the run, however the run ends, and a replacement worker that does
not list `quick`, give no estimate (`unverified`, or the op is refused as a
benchmark that could not start). A worker thread that cannot start fails the
feed. The runner is released before `bench_done`. Its `bench_done` says
`outcome: "estimate"`, the `estimate` (`pages_per_second`, `window_seconds`,
`pages_measured`, `passes`: the sample passes its pages came from,
`boundaries`, `boundary_seconds`, `in_feed_seconds`: the window less its
boundaries, sent unrounded) or a `reason`, `feeds` (the feeds that started
work), `measured` (what the window held at the decision, either way), and
echoes the request with `mode`. While a quick run measures, its progress says
pages done but no rate. The server checks it (`verify_estimate`: the echo and
the `bench_done` naming `quick`, a ready that names no other mode, the window's
bounds, `boundaries` and `boundary_seconds` both present or both absent, zero
seconds with zero boundaries, fewer boundaries than intervals and fewer than
`feeds`, boundary seconds no longer than the window (both are rounded to a
millisecond, so a window that is nearly all refill can read as equal),
`in_feed_seconds` positive and the window less `boundary_seconds`, and the rate
being in-feed intervals over `in_feed_seconds` within the rounding of the rate
as sent, four decimals, nothing wider; without `in_feed_seconds`, some
positive in-feed time within a millisecond of the window less its boundaries
must give the rate sent; a full answer that names any mode is refused the same
way) and keeps it in memory only, per `(machine, row)`, with a
signature of the row's spec there and the machine's catalog and host
(`sched/quick.rs`). An ended estimate, with or without a number, lets the
row's claims run on that machine although its profile still owes the full
search (the claim gate's `quick_lets_run`). The full search is asked for, as
an ordinary autobench, at the first of: a volume finished on that machine since
the estimate ended, or the machine idle (not held, no line, no claim, every lane
found nothing). It is asked for at the start of `pump`, before lanes are
topped up, so it waits for what is out and no new volume starts first. Nothing
of a quick run is stored, kept as a result (`bench.recent`), applied, or read
by `machine_bench`, the presets' speeds, `.ocr-bench.json` or the profile; the
full result removes it. Every way a quick run ends without an answer is no
failure and starts no backoff: no estimate, a fatal, a cancel by hand, and the
120 s limit after `bench_ready` (the run is cancelled) all leave "no
estimate", and the volumes run. A machine that leaves while one is queued or
running is not parked: the entry is forgotten and the next claim asks afresh.
A row disabled, removed or changed drops its estimates (`apply_settings`), and
an answer about a row no longer run that way is read as nothing. The follow-up
runs on every message but reads only memory until a volume finished or the
machine is idle; it asks nothing of a machine that is registered but not yet
connected (a parked full search comes back with the socket). Its log line says
it is the tuning that follows the first estimate, not a benchmark before the
row runs there. An automatic
estimate is admitted on the placement the machine runs (`machine_row_pools`),
as claims are. A paused machine's unsent estimate is looked at
on every message without reading a profile: only a row disabled or gone retires
it then, and the rest is decided when the machine resumes. A benchmark by hand
of the same row and machine replaces a queued or running estimate in place, in
its line and the global order (the running one is cancelled, its answer
ignored, the machine stays held); one asked for after the estimate ended is an
ordinary benchmark by hand. A kept result by hand clears the pair's failure and
estimate, and a full search by hand of the pair is the follow-up the estimate
names (`full_search`). A
failed full search afterwards keeps part A's backoff, and its retry is the full
search. A benchmark by hand is never quick (`BenchRequest.quick` counts only on
the scheduler's own automatic request). A processor without `bench_modes`, or
a server that never sends `mode`, sees exactly the earlier protocol.

## Remote processors

A processor is a client of the library, not a user: the `processor` role can
read files and use `/_processor/`, nothing else. It registers with its
hardware and its **catalog** (the engines and devices it can run, and what
each card computes in, see [Precision modes](#precision-modes)) and is only
ever offered rows its catalog can run.

**Protocol v3** (`docs/rust-port/PROTOCOL.md`). Everything is opened by the
processor, so it works behind NAT:

1. It trades its password for a bearer token (`POST /login/api/token`, kind
   `processor`) and registers (`POST /_processor/register`); a protocol
   mismatch is refused with the supported versions.
2. It opens **one WebSocket** (`GET /_processor/<id>/socket`) that carries
   every operation and event of every session, multiplexed by session id.
   WebSocket ping/pong does the liveness work; nothing arriving for the
   silence limit drops the processor.
3. The library sends `open_session`, then `volume` operations (at most two
   outstanding per session). For each one the processor fetches the archive
   with an ordinary `GET` (`Range` + `If-Range` against the strong `ETag`
   resumes a broken download), reports `fetch` progress, then
   `volume_started`, `page`s and `stats`.
4. A finished sidecar is sent as a plain `PUT`
   (`/_processor/<id>/results/<sid>/<claim>`, with its sha256) *before*
   `volume_done`; the upload streams to a temporary file, is verified against
   the sha256, and is collected like a local result.

A proxy must pass the WebSocket upgrade and not buffer or cap the uploads;
see [deployment](deployment.md#remote-ocr-processors-behind-a-proxy).

**Whole archives.** A processor downloads the whole `.cbz` before its OCR
reads a page of it: the volume being read and the one on deck, held in RAM
(`processor.archive_memory_mb`; Linux only, as in-memory files the kernel
frees even after a crash) or, when they do not fit, in the processor's
storage; with no room for either, the claim goes back as `no_room`. Every
member's CRC-32 is checked against the archive's own directory before OCR
starts: a copy damaged in transit is fetched again, and a copy
damaged at the library (the same bad bytes twice) is handled exactly as the
library would handle it locally. A volume the processor cannot deliver goes
back to the queue with a reason class; **a single return never fails the
volume**. `MOKURO_NGINX_ACCEL=1` without nginx in front turns every download
into an empty answer; processors detect that and give those volumes back.

**Kept archives.** When the library takes work by volume, a claim whose
volume has more jobs for the same processor says `keep_archive`, and names
the archive's strong ETag (the one a GET serves). After the claim, when its
run completed (not after a failed, cancelled or released one), the processor
keeps its copy, by archive path, size and ETag, at most one copy per session
slot (the oldest goes first); the volume's next claim uses it when its size
and ETag still match, and its `fetch ready` says `reused` (the library does
not count it as a download). The copy is the archive as it was when the op
was sent, so the claim is of that version: if the library's file has changed
since (replaced outside WebDAV, so nothing cancelled the claim), the result is
discarded when it comes back and the job goes back to the queue. Nothing is
cancelled: a processor takes a cancel naming a claim for one of its whole
session, and the session's other volumes would be blamed for its end. The
library may wait hours for the volume's next job (a storage hold, a
benchmark), so a copy has no short time limit: every remote op names the
archives the library still runs on that processor (`kept_archives`, empty by
generation), and a copy of any other archive is dropped then. A copy kept 6
hours with no job of its volume goes on its own
(a processor that got no further op). A kept copy also gives way to a new
download that needs its room: a RAM copy when the machine is short of memory
(not when only the RAM budget is full: the new archive then goes to disk, a
local write being cheaper than the volume's next download); when the disk is
short, a disk copy, or a RAM copy when the new archive may go to RAM; none
when the processor's storage cannot be used at all. An archive larger than
the whole RAM budget goes to disk and drops no RAM copy. Kept copies go when
the connection ends, and again when the next one starts. A processor that
does not know the field downloads every claim, as before.

When a processor gives a volume back undelivered, the library judges it from
its own file: a file that is gone or has changed size is simply offered
again; after a `stalled` or `differs` return the library reads its own copy
and records a failure of the volume if that read errors. Otherwise a return
costs the volume nothing, except that a processor's first return after a
delivery counts against it (`no_room` never does): the third counted return
of the same unchanged file records the volume as failed.
Several such returns in a row hold that processor for a while, doubling up to
an hour. The library writes every sidecar itself, behind the same per-path
write lock WebDAV uses, after validating it, normalising it and recording its
provenance.

**Profiles.** Each processor has a profile on the library,
`<storage>/processors/<name>.json`: its host, its catalog and, per
generation, its pools, its last benchmark and the evidence of its runs. An
entry is tied to the row's recipe (engine, detector, patch budget); change
any of them and every machine measures the row afresh. A processor's numbers
never move another machine's rates or congestion history.

**Failure handling.** A processor that drops mid-volume returns its claims
unrecorded and reconnects with a backoff from 5 seconds to 5 minutes. A
pipeline that will not start on it stops that generation on that machine
only, with a backoff, and blames no volume. A socket that closes with a
session still open is a disconnect, never a crash. Disabling, deleting,
re-roling or re-passwording its account cuts it off within about 15 seconds
(the account is re-checked on that cadence); a refused login is logged,
listed in the Processors card and ends the processor with a non-zero exit.

The library and processor must speak the same protocol version; a mismatch is
refused at registration.

## Earliest-finish scheduling

Every slot on every machine is a **lane**: `ocr.concurrency` of the library's
own (when it processes locally) plus each connected processor's
`max_sessions`. When a lane asks for work, the scheduler walks the queue in
its normal order (up to 256 volumes) and assigns each volume, in turn, to the
lane that would **finish it first**: that lane's current work, plus the row's
startup unless the lane already has a session open on that row, plus the
volume's pages at that machine's measured speed. Each lane's finish time
includes what the walk has already given it, so this is list scheduling, not
"is someone else faster": a slow machine is still fed further down a long
queue, while a lone volume (or the last few of a queue) goes to the machine
that finishes it first. The asking lane keeps a volume it would finish within
10% (at most 5 s) plus 2 s of the best other lane. The walk stops at the first
volume given to the asking lane, which it takes. By volume, the walk covers
only volumes nobody owns: an owned volume's jobs stay with its lane, and a
lane that owns a volume with jobs left is not a candidate for other work.

Volumes the walk gave to another lane are left for it, with a deadline: the
predicted start plus a 15-second grace. A prediction is not a promise: past
the deadline anyone may take the volume. When a volume has no sidecar yet,
its page count comes from its archive; when a lane has no speed for the row
at all, the walk cannot be priced and the plain first-come rule applies.

**Speeds.** A machine's speed on a row comes from the volumes it has
finished since the server started, blended with older evidence that weighs
as much as 64 pages of them: for the library's own hardware its history of
past runs, else its saved benchmark; for a processor, its saved benchmark. A
processor with no evidence of its own borrows this server's speed for the
row, then another processor's, then the library's benchmark. The finished
volumes are fitted as a fixed per-volume cost (0-60 s) plus a cost per
page, each older volume counting half as much as the next; while they all
have the same page count, a plain average is used instead. A session's
opening volume counts only while nothing else does, and a volume in flight
is blended in as it proves itself. A rate is always pages over the time
between page emissions; startup is charged separately, once per session. A
volume read while the host was busy with something else (CPU pressure at or
above 60%, or other processes using at least half the host's CPU; measured
on Linux only) is not learned as the machine's speed, and its queue card
says "host busy".

The queue page's finishing times come from the same model, simulated over
every lane.

## The `ppocr-manga` engine: lines, not bubbles

Every engine in 0.7 starts from the `ppocr-manga` line detector and the
same layout step; `hayai-nova` and `paddle-manga` add a second read of each
line ([below](#two-reads-per-line-engines-on-the-ppocr-manga-detector)).
`ppocr-manga` (a PP-OCRv6 DBNet line detector and SVTR-CTC recognizer fine-tuned on manga, running in
ONNX Runtime on the CPU) detects and reads **lines**: each is a rotated
rectangle with its text and a confidence. A geometry-only layout step then:

- removes furigana (small kana lines hugging a kanji column) and emphasis
  dots;
- groups lines into bubbles on manga and, where a page has a text body of
  long aligned columns, into one block per **paragraph**;
- orders blocks for reading (tier by tier on manga, right to left in a novel
  body, page numbers and running titles outside the flow);
- leaves out lone low-confidence reads, which on illustration pages are
  hatching and logos.

Because readers lay a line's characters on a uniform grid, a skipped cell
would shift every later character off its glyph, so the decoder gives
skipped cells back: a blank cell after `！`/`？`, the second cell of a `――`,
and a cell full of ink that decoded as nothing (a glyph the model cannot
name) written as the geta mark `〓` so the line keeps its length.

Repairs that need the page image run between recognition and layout: pieces
of one printed column that the detector cut apart are read again as one
line; each line's ends are probed for a bracket or stop the tight box left
outside; and kanji the recognizer doubted are put to a vote against two
slightly wider crops. A last text pass undoes systematic slips of a
recognizer without a language model (katakana read as look-alike kanji or
hiragana, a stray small `ュ`, a dash read as long-vowel marks).

`lines_coords` are the rotated quads, corners in the line's own upright frame
(top-left, top-right, bottom-right, bottom-left), so a reader can render a
slanted line slanted. Known limits: rare kanji can be misread confidently;
text tilted more than 45° is taken for the other orientation; a table of
contents set as widely spaced short columns may read as rows.

## Two reads per line: engines on the `ppocr-manga` detector

A row of `hayai-nova` or `paddle-manga` reads the page first exactly as the
`ppocr-manga` engine does (detection, the CTC read, split columns joined,
clipped brackets recovered, furigana separated). The row's engine then reads
a deskewed crop of every non-furigana line, and the two reads are merged per
line by sequence alignment:

- the engine's kana and kanji win, except that single plain kana the CTC
  read has at confidence 0.995 or higher replace the engine's kana;
- the CTC read restores what a sentence-writing decoder drops or folds:
  opening and closing brackets and stops, full-width `！` `？` `……` and
  digits, blank cells, the second cell of a `――`, word gaps in Latin text;
- glyphs the engine skipped, kanji included, come back where the CTC read
  has every one of them at confidence 0.94 or higher and the stretch is
  anchored on both sides;
- on `paddle-manga` rows, lines the two reads still differ on are read once
  more from a wider crop, and two reads out of three settle each single-glyph
  difference;
- an engine runaway or an empty read falls back to the CTC line;
  `paddle-manga`'s token budget is tied to the quad's glyph room, while
  `hayai-nova` uses a fixed 96-token maximum;
- on one- and two-glyph lines, which give a language model no context, a
  confident CTC kanji read stands;
- a line only the engine could read is written when the detector is sure of
  its box (score ≥ 0.80), when it is display lettering (score ≥ 0.60, at
  least two body pitches thick, 4+ glyphs: hand-lettered sound effects), or
  when it is a body-sized line with a parallel neighbour (score ≥ 0.65);
  otherwise, or when the engine looped, it keeps the CTC text.

Nothing extra is written into the sidecar. This pairing is the one to use for
scanned novels: the line detector finds every column and the engine reads the
rare kanji the small recognizer gets wrong.

## Models, provenance and pins

hayai-nova and paddle-manga are compiled libtorch packages of Apache-2.0 weights, one
per engine, precision and device type, produced by `tools/torch_export/` (a
Python development tool that never runs on a user's machine) and published
as the `torch-models-v1` release assets with a manifest of sha256 hashes and
the source model revisions; the recognizers' host files are in the `models-v1`
release. The PP-OCR files, and the opt-in models (`ctd-lines`, `charspot-small`,
`nar-small`), are fetched from their authors' repositories at a pinned revision
and checked against the hashes compiled into the program; `nar-small`'s ONNX graph,
which holds no weights, comes from this project's `textbox-graphs-v1` release, and its
compiled libtorch graphs for the GPU route, which hold none either and bind the same
author's `model.safetensors` at load, from the `textbox-torch-v1` release. A full build downloads what it needs into
`<storage>/models/`, verifies it and unpacks the packages there (see
[configuration](configuration.md#ocr-models) and
[`rust-port/TORCH-BACKEND.md`](rust-port/TORCH-BACKEND.md)). Every source
repo is pinned to a commit; a changed export is a new release, never a
re-upload under the same tag.

Every sidecar a composed engine writes carries a top-level `ocr_engine`
block, and the server stamps one onto every non-primary layer that lacks it;
this is how a reader tells server OCR from a layer a person edited:

```json
"ocr_engine": {
  "id": "hayai-nova",
  "revision": 2,
  "recognizer": "JustANormalTinkerer/hayai-ocr-v2.5-nova",
  "detector": "ppocr-manga",
  "generator": "mokuro-bunko 0.7.0",
  "patch_budget": 512,
  "precision": "fp16",
  "weights": { "JustANormalTinkerer/hayai-ocr-v2.5-nova": "<commit sha>", "…": "…" }
}
```

### Who wrote each sidecar

The file says what read it; the database says which machine. Every sidecar
the scheduler installs, from a local run or a processor, gets a row in the
`ocr_sidecars` table: the sidecar's library path, its volume, the generation
(id and name), the machine (`local` or the processor's name) and account, the
engine, detector and precision, the build that wrote it, pages and failed
pages, and the archive's size and mtime at the time.

There is one row per file on disk. A re-run replaces it. It is deleted when
the file goes: its volume is deleted or moved away over WebDAV, the sidecar
itself is deleted or overwritten over WebDAV, or the corrupt-sidecar sweep
removes it. A series folder moved over WebDAV takes its rows with it. A
sidecar with no row has an unknown producer (it predates the table, or
arrived some other way) and is never attributed.

On the admin card's History line, a machine's share of a generation comes
from these rows (its sidecars of that row on disk now), so every machine's
share adds up to at most the total; the All view counts the row's sidecar
files on disk, unknown producers included. Every write and every refused
result is also in the audit log (see [configuration](configuration.md#audit-log)).

## `hayai-nova`'s patch budget

`patch_budget` is `max_num_patches` for hayai-nova's SigLIP2-NaFlex vision
tower. NaFlex fits the crop to the 16×16 patch grid that packs closest to the
budget, keeping its aspect ratio, then pads to exactly the budget, so the
budget *is* the resolution a line is read at: on a long vertical column it
buys 4, 5 or 6 patch rows across the glyph at 256, 384 or 512. Every
backend reads at all three: libtorch's packages keep a static axis of 512
patches, and a smaller budget resizes the crop for it and masks the rest of
the axis; ncnn and WebGPU run each crop at its own patch count. Backend packs
from before 0.8.0 read 512 only (libtorch and ncnn refuse 256 and 384); 0.8.0
does not load them and installs its own (backend packs are tied to the
release). A development pack that still reads 512 only makes the session ask
for a pack update (`mokuro-bunko install-ocr --force`).
The memory difference across the whole range is small next to the model
itself, so lowering the budget saves time, not memory. 512 is the default rather than the model card's 384 because on the
model author's own benchmark 384 reads worse than the previous hayai model
and only 512 beats it; dense vertical lettering and novel columns are exactly
where the difference shows.
