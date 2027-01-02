# Processor protocol v3 (0.7)

Types: `crates/bunko-proto/src/lib.rs`. Semantics carried over from 0.5.2:
`spec/remote-processors.md` and `spec/ocr-scheduling.md` §9, §11, §16, §17.

## Why it changed from v2

v2 used an NDJSON assignment stream (a long GET) plus one length-framed chunked POST per
session for events, with the sidecar bytes inline. Those were workarounds for a threaded
WSGI server: cheroot's socket timeouts forced 3 s pings, and every open session cost a
server thread. v3 has:

- **one WebSocket per processor** (`GET /_processor/{pid}/socket`). It carries every op
  and every event of every session, multiplexed by `sid`. WebSocket ping/pong frames do
  the liveness work.
- **result uploads as plain `PUT`s** (`/_processor/{pid}/results/{sid}/{claim}`). They
  stream straight to a temp file, so a 30 MB sidecar never sits in memory or blocks
  control traffic.

Proxies: Caddy forwards WebSockets as-is. The bundled nginx template sets
`Upgrade`/`Connection` and `proxy_read_timeout 3600s` on `/_processor/`.

## Lifecycle

1. The processor trades its password for a bearer token:
   `POST /login/api/token {"kind":"processor","label":name}` (Basic auth). Every later
   request uses `Authorization: Bearer`. On a 401 it gets a new token and retries once; a
   second refusal means the account is gone, and it exits 1.
2. `POST /_processor/register` sends a `RegisterRequest`. A protocol mismatch gets 400
   `ProtocolMismatch` with `protocols: [3]` and `version`; `protocol: 0` is a probe.
   Name rules, reserved names, the 4-entries-per-account limit, the `max_sessions` clamp,
   409 for a name owned by another account, and 413 for an oversized identity are all as
   in v2.
3. The processor opens the socket. A second socket for the same `pid` drops the entry
   (409, register again).
4. The library sends `open_session{sid, generation}`. The processor loads the models and
   answers `ready{sid, …}`, or `fatal` and then `exit`.
5. The library sends `volume{…}` ops, at most 2 outstanding per session. For each one the
   processor fetches the archive (`GET` with `Range`/`If-Range` against the strong
   `ETag`), sending `fetch{state:"downloading"…}` progress and then
   `fetch{state:"ready"}` once the verified archive is in the pipeline. After that it
   sends `volume_started`, `page`…, and `stats`. When the volume is finished it `PUT`s
   the sidecar (headers `x-mokuro-sidecar-name`, `x-mokuro-sha256`) and then sends
   `volume_done{…, sidecar_sha256}`. The name (percent-encoded) must be exactly the
   op's `sidecar_name`, which is the volume's own and may hold characters Windows
   refuses (`? : * " < > |`) or be a device name (`CON.mokuro`). A name with a path
   separator or NUL, or not ending `.mokuro`, is refused with 400; any other name that
   is not the op's, with 409. Neither side uses it as a path: the processor holds the
   file as `result.mokuro` in its claim folder, and the library stores the upload the
   same way. If the upload fails, it sends `volume_failed` with
   "the finished sidecar could not be sent from the processor".
6. A claim that never reached the pipeline is sent back as `volume_returned{class,…}`
   (see the v2 class table), and the library requeues it without a failure. After
   `DOWNLOAD_RETURN_LIMIT` (3) counted returns of the same file (`no_room` never
   counts), the library records the volume as failed ("download failed on N tries …").
   A `stalled` or `differs` return fails it at once if the library cannot read its own
   copy of the archive.
7. `cancel{sid, claim}` records nothing for that claim. `close_session{sid}` finishes
   the volumes its runner has and then sends `exit`; a volume that had not reached the
   runner (still downloading, or waiting) goes back with that `exit`.
   Every session ends with exactly one `exit`, and that settles its books:
   `exit{unfinished:[…]}` (0.8, additive) names the claims the runner had and did not
   finish, and only those may be blamed for the end. Every other claim the library still
   counts in the session goes back to the queue unrecorded, also one it sent before it
   heard of the end. So the processor does not answer an op for a session that has said
   its `exit`, nor a volume for one that has said `fatal`. Without the field (an older
   processor, or a session that was never `ready`) the oldest delivered claim answers, as
   before. A runner that cannot go on says `fatal` before it lets its models go, so
   nothing more is sent to it while it does.
8. The processor is gone when any of these happens: the socket closes, nothing has
   arrived for `SILENCE_SECONDS`, the account check fails (every 15 s), or it
   re-registers under the same name. All its claims then go back to the queue
   unrecorded, and no row is struck. If the socket closes while a session is still open,
   that is a disconnect, never a runner crash. This keeps v2's `_ended_without_exit`
   rule.
9. **Owner pause** (0.7, additive; docs/rust-port/GUI.md §3). A processor whose owner
   paused it sends `availability{paused, until, reason}` (wire:
   `{"event":"availability","paused":true,"until":"<RFC 3339>|null","reason":"user"|"schedule"|null}`),
   and `availability{paused:false}` when it resumes. `RegisterRequest.availability`
   (optional) carries the same object, so a processor that restarts paused is offered
   nothing from its first moment. The library stops offering a paused machine work
   (no lanes, no benchmarks: queueing one is 409) and shows the pause in
   `/_admin/api/processors` (`pause`). `released{claims:[…]}` hands claims back: with
   `after_volume` the claims not yet in the pipeline, with `now` all of them (the
   processor also abandons its sessions and sends their `exit`). The library requeues
   released claims at once and records nothing for them; a session that ends while its
   machine is paused is not blamed (no strike, no start-failure backoff). While paused a
   processor answers `volume` with `released`, `open_session` with `exit`, and a bench
   with `fatal` + `exit`. **Installing** (0.7, additive): a processor whose OCR backend
   is still downloading in the background registers at once with
   `availability{paused:true, reason:"installing", install:{state, stage, percent,
   done_bytes, total_bytes, variant, pack, …}}` (`bunko_proto::OcrInstall`), repeats it
   as the install moves (at most once a second, any new stage at once), treats offered
   work as while paused, and when the install is done registers again (a fresh
   catalog); a failed install says `availability{paused:false}` (or the owner's pause).
   The library shows "installing OCR backend: NN%" in the processor list
   (`pause.install`) and logs only the transitions. Libraries 0.7.0-beta.1 to beta.3
   ignore `install` and treat an installing processor as an ordinary pause (listed as
   paused, without progress). Pre-0.7 (v2) libraries refuse a v3 registration.
   **OCR does not start** (0.8, additive): a processor whose OCR worker does not start
   registers with an empty catalog and `availability{paused:true, reason:"no-ocr",
   install:{state:"failed", stage:"failed", message, needs_owner}}`: `message` says why,
   `needs_owner` that it will not start by itself (its program is missing, may not be
   run, or does not know the command). It answers offered work as while paused, keeps
   the connection, and goes on trying after longer and longer waits (5 s doubled up to
   5 min; at once 5 min with `needs_owner`). The waits go on across a reconnect: a socket
   that drops brings no try forward. A try that fails for another reason sends the
   `availability` again. Once a worker starts it registers again,
   with what that one runs. The library logs it, and shows it in the processor list.
   Older libraries show an ordinary pause.
   **OCR worker being replaced** (0.8, additive): a processor that lets go of an OCR
   worker that grew ("Local processing", Recycle) says `availability{paused:true,
   reason:"replacing"}`, with after-volume semantics, and `availability{paused:false}`
   (or whichever pause is left) once the old worker is gone and all it said is passed on.
   The connection and the registration stay. The library shows "Replacing OCR worker",
   queues a benchmark asked for meanwhile, and sends again one that crossed the word and
   was refused (`fatal` "this processor is replacing its OCR worker", then `exit`). As in
   any pause, a benchmark that is queued starts only when the machine takes work again. Unlike the other pauses this one excuses nothing: a session that ends
   badly meanwhile is judged as at any other time. Older libraries show an ordinary pause.
   The pauses are held apart: work is taken again when none is left, whichever ends last.

10. **Version mismatch** (0.7, additive). The library compares the
   version the processor registers with (`host.version`, which every processor
   already sends) with its own, as semver precedence, and when they differ adds
   `version_mismatch` to the `RegisterReply`:
   `{"library_version":"0.7.1","processor_version":"0.7.0","relation":"library_newer"}`
   (`relation`: `library_newer`, `library_older`, or `unknown` when a version does
   not parse). Equal versions: the field is absent. A field in the reply rather than
   an op on the socket because the versions only change across a reconnect (a
   library that updates restarts, so every processor registers again) and an older
   processor ignores an unknown reply field, where an unknown op would be an
   unreadable frame. It is the trigger of a processor's opt-in automatic update
   (`processor.auto_update`): with `library_newer` the processor drains (an
   `availability{paused:true, reason:"update"}`, after-volume semantics, so the
   claims not yet in the pipeline come back as `released` and the running volumes
   finish and upload), installs exactly `library_version`, closes the socket and
   restarts; it re-registers on the new version. With `library_older` it never
   downgrades and only reports. The processor reports progress with the event
   `update_status` (wire: `{"event":"update_status","state":"waiting","version":"0.7.1",
   "message":"…","action":"…"}`; `state`: `waiting`, `installing`, `restarting`,
   `failed`, `blocked`, `off`, `idle`), sent only to a library that sent
   `version_mismatch`. The library keeps the last one per registration and shows it,
   with the mismatch, in `/_admin/api/processors` (`version_mismatch`, `update`).
   Older libraries send no field (nothing happens: a processor compares only to
   report) and log and drop the event.

11. **The library's engines** (0.7, additive). The `RegisterReply` carries `engines`:
   the engines of the library's enabled generations, once each with its precision
   mode (`[{"engine":"hayai-nova","precision":"auto-accuracy"}]`). The processor keeps
   the list in `<storage>/library-engines.json` and downloads ahead of work only those
   engines' models (`install-ocr`, `models download`); when the list names an engine
   whose files are missing it fetches them in the background, then registers again.
   The catalog still lists every engine the processor could run, since a session's
   models are fetched when it opens. Older libraries send no field (the processor
   fetches PP-OCR's models only, and the rest when a session needs them); older
   processors ignore it.

## Local processing

The full build runs the same `bunko-processor` code in a worker process of the server,
`mokuro-bunko ocr-worker` (hidden), so the server process itself loads no OCR backend,
model or GPU runtime. The archive path in `volume` is a local filesystem path, and the
"upload" is the worker writing the sidecar into the volume's workspace under
`<storage>/.processing`, which the server collects.

The server and its worker speak JSON lines over the worker's standard input and
output (`bunko-processor` `worker/wire.rs`): one object per line, adjacently tagged
(`{"t": "op", "c": {...}}`), at most 1 MiB (`MAX_FRAME_BYTES`) each. The worker's
standard error is its log, which the server logs as its own (each line keeps its level
and target; any other line is a warning). Before anything loads, the worker points its
standard output at standard error and keeps a descriptor of its own for the frames, so
a native library that prints cannot corrupt a frame; a line on the frame stream that is
not a frame is logged as a warning and skipped. Nothing over the cap is sent: an op
that big fails what it is for (a `volume` its volume, with `volume_failed`; an
`open_session` with `spawn_failed`; a `bench` with `fatal`) and the worker runs on; an
event that big fails its session or benchmark (the worker cancels it and says `fatal`
instead). The server never waits on its worker's input: it holds what the input has no
room for, up to 8 MiB, and a worker that falls further behind, or whose input takes
none of what is written to it for 60 s while more waits, is wedged and killed (that
clock runs only while its input is full and the server is writing to it, never while
the server waits on its own scheduler; one whose input breaks has ended by itself: a
crash). The
worker, whose sessions never wait to say something, holds what the server has not
read yet: past 1024 waiting events it drops new progress events (`page`, `stats`,
`bench_progress`, which a later one supersedes) and keeps every other one.

| Direction | Frame | Content | When |
|---|---|---|---|
| worker → server | `hello` | `protocol`, `version`, `pid`, `catalog`, `host`, `report` | once, first, when the worker has opened its engines |
| worker → server | `failed` | `error` | instead of `hello` when it cannot start; then it exits 1 |
| worker → server | `event` | a protocol `Event`, as is | every event |
| server → worker | `op` | a protocol `Op`, as is | every op the scheduler sends |
| server → worker | `pause` | the owner's pause (`null`: none) | right after `hello`, then at every change |
| server → worker | `library` | the library's address and account, the processor's name, its token, the results path | a processor's worker only (below): once, before the first `op` |
| worker → server | `lost` | `reason` | a processor's worker only: its library refuses it, so the connection has to end |
| server → worker | `leave` | `wait_ms` | the worker leaves silently, giving its sessions up to `wait_ms`, and exits 0; the end of its input does the same |

`protocol` is `WORKER_PROTOCOL` (2); `report` is what the binary shows on the admin
panel's This server (the packs open, the Vulkan runtimes, the models plan), opaque to
`bunko-processor`. A worker whose `protocol` or `version` is not the server's own is
refused (its executable was replaced under the server: the server says to restart it).

The server's side (`worker::host`) is what the scheduler sees as the local processor,
and it is always there while OCR on this machine is on:

- **Registration.** The first worker starts with the server's OCR, to say what this
  machine can run: machine `local` registers with its `hello`'s catalog and host and
  stays registered while no worker runs. A later worker that offers other engines,
  devices or host is logged as a warning and bumps `HostLink.changed`; the server then
  holds new local claims and, once none of its claims is in flight and no benchmark of
  it is sent or being built (at once when idle),
  registers the machine anew (`restart_local`), so no session opens against engines or
  devices the worker no longer has. A first worker
  that does not start is retried after 30 s, 2 min, 10 min, then every 30 min while OCR
  on this machine is on.
- **Hello.** The worker's first frame says its frame protocol (`WORKER_PROTOCOL`, 2: it
  knows the `library` frame) and its version. One that says another protocol or version
  is let go of before it is told anything: neither an op nor the library's account.
- **Wake.** With no worker running, an `open_session` or `bench` starts one (at least
  2 s after the last one ended) and waits for its `hello` with the op; other ops name
  nothing open and are dropped. While paused, an `open_session` or `bench` is refused
  there as the worker's hub would refuse it (`exit`, after a benchmark's `fatal`), and no
  worker starts for it. The pause is always announced (`availability`) by the server's
  side, whether a worker runs or not. Up to 256 ops wait for a worker that is starting, or
  leaving because it was idle.
- **Start failure.** A worker that cannot be spawned, says `failed`, ends, is refused,
  says an `event` before its `hello`, or says no `hello` within 120 s did not start: every
  waiting `open_session` and `bench` gets `spawn_failed`, then `exit{1}`, a session's with
  an empty `unfinished`: no worker saw its volumes, and they go back to the queue
  unrecorded with the `exit` (no `released` comes first). The scheduler blames no volume
  and backs the row's start off on that machine. On this server that is all. From a
  processor, whose host answers the same way over the socket, it is a strike on that
  machine too, as for any runner of a processor that ends before its `ready` (two in a row
  stop the row there for the scan). From the `spawn_failed` (or a `fatal`) on the session
  drains: nothing more is handed to it.
- **Idle exit.** With no session and no benchmark open for 60 s the worker is told to
  `leave`; its memory, GPU memory included, goes with it. Two workers never run at
  once: ops that arrive while one leaves wait for it to be gone, then start the next. A
  worker that was killed and has not exited 2 s later (stuck in a GPU driver's
  teardown) is let go of for its sessions, but the next starts only once it has
  exited; still there 30 s after its kill, it fails the starts that wait for it (their
  rows back off) rather than put a second worker on the GPU beside it. So it is across
  a retire: the first worker of the next start of this server's OCR waits (at most
  30 s, else that start fails and is retried) for every earlier one to have exited.
- **Recycle.** What the engines hold grows while they work and goes only with their
  process, so a worker past its share is replaced between two volumes. After a volume, a
  session or a benchmark ends, the host looks at it: past the memory limit
  (`ocr.worker_memory_mb`; default half of the machine's memory from 3 to 12 GB) once it
  is 10 minutes old, or after 250 sessions once it is an hour old, whichever is first. A benchmark in progress
  is waited for. The replacement is then a pause of its own, and the scheduler does the
  rest as for any pause: the server says `availability{paused:true, reason:"replacing"}`,
  then tells the worker to pause after the running volume; what the worker has not
  started comes back with `released`, the scheduler closes the sessions, and volumes being
  read finish. With nothing open the worker is told to `leave`. Once it has exited, and
  all it said is passed on, `availability{paused:false}` ends the replacement (or the
  owner's pause is said again, if there is one), and the next work starts the next worker
  by the rules of the idle exit. Every volume is the scheduler's at every moment: nothing
  is kept for the next worker. An `open_session` or `bench` that crosses the word is
  refused as in any pause, by the worker, or by the server while the worker leaves; the
  scheduler queues such a benchmark again (its `fatal` names the replacement, so also when
  the owner's pause is what the machine said last). A worker that has read all it had and does not
  end its closed sessions within 60 s (10 min if one of them is still loading its models)
  is wedged: it is killed, and no volume is blamed. One that does not leave is killed as in
  "Retire". The replacement ends only when the old worker has exited, however long that
  takes: work taken before could only fail. If it is still there 30 s after its kill, the
  log says so once, and the machine stays `replacing`. A crash meanwhile ends as any crash,
  and a volume sent behind the pause is not among what it can be blamed on. A closed session
  that still loads its models stays with the scheduler until its `exit` (or, if none
  comes, until the machine takes work again), also when the owner's pause is said
  meanwhile, so a load that fails then backs the row off as at any other time. (One that
  fails while the owner's pause is the one in force is nobody's failure, as ever.)
- **What comes too late.** After a session's `fatal` or `spawn_failed` a volume that comes
  for it is dropped, and so is any op after its `exit`: they crossed, and the `exit`
  settles them ("Lifecycle" 7). A resume that comes with new work is told to the worker
  before that work; a pause still comes before the volumes it gives back.
- **Crash.** A worker that ends while it runs, or that the server kills (it breaks the
  protocol: a line over the cap, a second `hello`; it is wedged: its input is not read,
  a cancelled session does not end, or it does not leave in time), takes its sessions
  down. The events it said before are passed on first, and the
  scratch the open sessions and benchmarks leave is removed (every claim directory but
  those whose `volume_done` was passed on). Then each open session ends by who answers
  for it:
  - A session that was `ready` when the worker ended by itself (a crash, an OOM kill:
    its output ended or its input broke before the server decided to kill it, whatever
    its process reports in the end, and also when the server had to kill what was left
    of it, still exiting 2 s on, to reap it) or was killed for that very session is a
    runner that died: `fatal` + `exit` (the
    worker's exit code, or minus its signal, as the returncode; never 0). The scheduler
    handles it as a local runner crash: the oldest claim the runner had gets a failure
    record, the others go back unrecorded, and a session that finished nothing is a
    strike (two in a row stop the row on this server for the scan).
  - Any other session gets `spawn_failed` + `exit{1}`: one that was not `ready` had
    read no volume (its models were loading), and one beside the session the kill was
    for did nothing wrong. Its claims go back unrecorded and it is no strike; one that
    was not `ready` also backs its row's start off, as a worker that did not start
    does (so a worker that dies at every load is tried less and less often), and the
    claims of one that was `ready` wait for the next scan (what it read may still be
    what broke the worker, so it is not offered to the next one at once).

  Every open benchmark gets `fatal` + `exit{1}`. The server goes on; the next volume
  starts a new worker. A cancelled session that says no `exit` within 60 s has a wedged
  runner, and the worker is killed for it (time the server spends waiting on its own
  scheduler does not count, and what the worker said already is read before the
  server decides). A runner sees its cancel only once its
  models are loaded (and loads take turns), so for a session cancelled while they load
  the 60 s start at its `ready`; one that says neither `ready` nor `exit` within 10 min
  (the scheduler's own wedge time) is wedged too, and that kill blames no session.
- **Retire.** Turning OCR on this machine off, a restart of this server's OCR (another
  backend, an install's end, a worker that offers other engines or devices) and the
  server's stop drop the op channel: the worker is
  told to `leave` (10 s), killed 2 s after that, and nothing is synthesized, since the
  scheduler already let go of the machine.
- **Never an orphan.** The worker exits when its input ends or its parent is no longer
  the server; on Linux it also gets `PR_SET_PDEATHSIG` (`SIGKILL`) and runs as
  `/proc/self/exe`, so it is the server's own build even after an update replaced the
  file; on Windows it is in a job object that kills it when the server goes.
- **Configuration.** Each worker runs with the OCR settings the server's scheduler runs
  with at its spawn, on its command line (`--settings`: the storage, the backend with
  `serve --ocr` winning, `ocr.concurrency` as its jobs; nothing secret); it reads no configuration file. The server hands them over before each start
  and at each settings apply, so a worker the host starts later gets what was applied.

**A processor's worker.** `processor serve` keeps the same host over the same worker,
one host for each connection to its library. The process that holds the socket passes ops
and events on; the worker downloads the archives, reads them and uploads the sidecars. It
gets the library's address and account in a `library` frame, never on its command line,
and no log line shows them; `MOKURO_PROCESSOR_PASSWORD` and the server's own secret
variables are taken out of every worker's environment. It clears the processor's work
folder before it takes work: the worker before it is gone by then. The login comes first, so no worker starts for a library that
cannot be reached; then the first worker's `hello` is what the machine registers with. A
later worker that offers other engines or devices makes the processor register again. The
owner's pause, an update's drain and the background install are kept by the process that
holds the socket. A worker that dies with work in hand ends the connection without a word,
as the processor's own death did: the library takes the claims back and blames nothing.
One that dies or leaves with nothing to do costs nothing. One that does not start leaves
the processor connected without OCR (`no-ocr`, "Lifecycle" 9). A worker of another version (the
program was updated by hand, on a system that starts it from the file) makes the
processor restart into that version. Its limit is
`processor.worker_memory_mb`.

The scheduler registers the local processor as machine `local` with a few rules of its
own: it gets work only while `ocr.local_processing` is on, the silence timeout and the
archive-download circuit breaker do not apply to it, its stage placement comes from the
generation's hand-set pools rather than a per-machine profile, and the UI shows it as
"this server".
