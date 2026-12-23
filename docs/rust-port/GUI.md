# Desktop GUI: one web interface, local pages and the tray (0.7)

**Status:** built; describes the code of 0.7 (released as 0.7.0; first designed 2026-10-04,
reshaped in 0.7.0-beta.4). **Owner decisions:** browser UI + native tray; a library server is
set up and run from **its own web pages**, the same on the desktop, from another computer
and in Docker; the desktop app keeps only what is local (the first screen and a
processor's pages); *everything that is a flag in the CLI* has a home in a page, the tray
or a "CLI-only because …" row (GUI-COVERAGE.md); tray pause offers both "after this
volume" and "now" (plus timed pauses); tray on Windows, macOS and Linux.

## 1. Pieces

```
 mokuro-bunko tray (same program)            browser (default browser)
   ├─ menu: version, status, stats,            ├─ the library server's own pages, any machine:
   │   pause/resume, Open admin panel,         │     /setup (first run), /_admin (This server, …)
   │   Open processor, Open library,           └─ local pages, this machine only (127.0.0.1):
   │   Set up…, Start at login, Quit                 /app/ first screen, /app/setup/processor,
   └─ talks to ──► local control API  ◄───────────── /app/settings, /app/dashboard
                    (127.0.0.1, token)               (served by the control listener)
                         │
          mokuro-bunko serve  |  mokuro-bunko processor serve  |  mokuro-bunko gui
```

- **The library server's own pages** (`bunko-server`), the same locally, remotely and in
  Docker:
  - `/setup`, the first-run wizard: admin account, who may join, remote access (tunnel,
    Dynamic DNS, HTTPS, other web apps' CORS origins), OCR on this machine (a toggle, on
    when a usable GPU is found; backend Auto, CPU or the GPU found). `POST
    /setup/api/complete` takes `{admin, registration, remote, ocr}`; the admin account and
    the remote and OCR answers are checked before the admin is made (an unknown
    registration mode is ignored, keeping the old one; the OCR answer is ignored on a
    server without local OCR). Values the environment sets are shown read-only for the
    registration mode and HTTPS (`GET /setup/api/options` `pinned`), the OCR backend
    (`backend_locked`) and OCR on/off (`local_locked`); others, such as `MOKURO_DYNDNS_*`,
    stay editable and the environment wins again at the next start. While no admin
    exists, every `/setup` route but `setup.css` and the code form answers only past the
    setup gate: localhost, the **setup code**, or a setup session the code earned. After
    that the page, its files and `GET /setup/api/status` answer anyone (`needs_setup:
    false` sends the page to `/`), and `POST /setup/api/complete` is 400 (403 from another
    address).
    While no admin exists the server logs a new one-time code at every start (`First
    run: create the admin account at http://…/setup (setup code: XXXXX-XXXXX)`); from
    another address `/setup` asks for it (5 tries per address, one more every 12 s;
    30 wrong codes from everyone within a minute replace the code, logged anew, so a
    flood never locks the owner out), or a script sends `X-Setup-Code`. The code lives
    in memory and dies once an admin exists. Certificate files may be named only from
    the server itself (elsewhere: the self-signed certificate). `options` answers 410
    once an admin exists. Finishing signs the admin in and opens `/_admin#server`;
    HTTPS turned on restarts the server. Until an admin exists a new server does not
    start the OCR install by itself; the setup's choice does (when
    `MOKURO_OCR_AUTO_INSTALL` allows).
  - **Admin panel → This server** (`/_admin/api/machine/*`, admin only, CSRF-checked;
    `bunko_server::machine::Machine`, implemented by the binary's `server_machine.rs`):
    OCR on/off (`ocr.local_processing`), the hardware, the backend in use, the
    preference (`ocr.backend`; locked when `MOKURO_OCR_BACKEND` or `serve --ocr` sets
    it), install / reinstall / remove with live progress (the background installer),
    engines and models (download, verify, details), `doctor`, the server log. A backend
    switch installs what is missing, and it, or the end of that install, restarts only
    this server's OCR, never the server: each OCR worker gets the backend from the
    server when it starts. The server opens no backend for the page: it plans the
    engines and models on each request from the configuration and the files as they
    are (a download or a
    generation change shows at once); what only an open backend knows, the device and
    precision each recognizer's compiled package is for and the Vulkan runtimes, is as
    the worker found it when it last started (`as_of`, seconds ago; null before its
    first start, or once the packs it saw were removed or replaced, when the compiled
    packages are not known), and a pack is `in_use` only while the worker that opened it
    runs, also once the backend preference changed under it (then only the compiled
    packages are not taken from it) (`worker_running`; a worker still starting shows none in use; `worker_last_exit`
    is how the last one ended, `{code, signal, ended, reason}`, `ended` being `left` (as
    told), `by_itself` (a crash) or `killed` (by this server, for `reason`); the page
    says when it crashed or was killed, and why). Remove takes effect at once on
    every system, and is refused ("This server's OCR is still stopping: try again in a
    moment") while the worker has not exited. Installs come only from the signed release
    or the `ocr-offline` folder next to the program; no page names a folder. One install
    at a time; 3 s between starts of an action (429).
- **Local control API** (in the existing binary): every long-running instance — `serve`
  (library server, incl. its local OCR), `processor serve`, and `gui` — listens on
  `127.0.0.1:<ephemeral>` and writes `<storage>/.control.json`
  `{role, pid, port, token, version, started_at}` (mode 0600; removed on clean exit). Requests
  carry `Authorization: Bearer <token>`. The token never goes into a URL (a URL ends up in
  the browser launcher's command line, which other local users can read, in the history and
  in terminal output): the browser gets a one-time `/app/login?c=<code>`, a single-use code
  valid for 5 minutes that a token holder asks for (`POST /control/login-code`), and the
  login sets the HttpOnly, SameSite=Strict cookie `bunko_control_<port>` holding the token
  (`Path=/`; cookies do not separate ports, so the browser also sends it to other ports on
  127.0.0.1). Never bound to a non-loopback address. The tray looks for `.control.json` in
  every server and processor storage the machine might use (the list is in §5), and trusts a
  `.control.json` only when (on Unix) it is a regular file owned by the user with no
  group/other permission bits.
- **The library server's pages in the app** (0.8, `admin.in_app`; §8): a library
  server the first screen makes has its `/setup` wizard and admin panel served on its
  control listener at `/app/library/` (the same handlers and files, prefix stripped,
  behind the control token) and opens no network port until it hosts readers.
- **The local pages** (`/app/...`, `crates/mokuro-bunko/src/gui/`), mounted on every
  control listener: the **first screen** (`/app/` with nothing set up: "Welcome to
  Mokuro Bunko / What is this Bunko for?", the library server's wizard's own three
  purposes, asked once, no header bar). **Add OCR to my manga** and
  **Host a shared library**: `POST /app/api/server/new {purpose}` writes a config
  (Bunko's folder at its default; the screen asks for another only when the default
  cannot be written; port 8080 or the next free one, probed on loopback only;
  `admin.in_app`), the tray runs `serve`, and the page goes on, signed in, to the
  server's wizard at the step after the purpose (`/app/library/setup?purpose=simple|host`:
  it does not ask again, and has no Back to the question): in Bunko's window the window
  follows it to that listener (§8, "In the window"), else the browser does. **Use this
  computer as a processor**: the pairing page; nothing is written or started for a
  library (`server/new` refuses `processor`). With something set up, `/app/` shows what is
  set up and what can be added (a processor beside a library; a library beside a
  processor: the first screen without the processor, `/app/?add=library`). The header
  shows only entries with something behind them (`/app/api/info` `nav`: none while
  nothing is set up; Processor only with a processor.yaml; Status not on `gui`);
  `/app/settings` without a processor goes to the pairing page. The processor's
  **pairing** (`/app/setup/processor`:
  the library and a tested login, this machine's name, sessions, working folder and
  automatic updates, the OCR choices; saving writes processor.yaml, keeps the OCR choices
  and starts the processor through the tray, else itself, then waits until the processor
  is up, not until it has connected: §4), its **status** (`/app/dashboard`) and
  **settings** (`/app/settings`:
  processor, OCR backend & models with the install page `/app/setup/ocr`, logs,
  diagnostics, updates). A library server has no local settings pages: its setup and
  settings are its own pages above.
- **`mokuro-bunko gui`**: the control API + local pages with nothing running yet (first
  run, or setting up a stopped machine), opens the browser at its one-time sign-in link
  (not with `--no-browser`, which only prints it), and exits a few seconds after the
  first screen or the pairing page hands the page on to a started instance
  (`/app/api/handoff`), when the tray that started it quits (`POST /control/stop`), or
  when no page has talked to it for 10 min. The tray runs it for "Set up…" and on a
  first run when nothing answers: where Bunko's window can show pages (§8) with
  `--no-browser`, and the tray opens the first screen on it in the window once it
  answers, as any other page; else `gui --open /app/`, the browser (the same pages in
  the same order).
- **`mokuro-bunko tray`** (crate `bunko-tray`, in the program since 0.7.0-beta.3; a separate
  `mokuro-bunko-tray` executable before): on Linux a StatusNotifierItem + dbusmenu on the
  session D-Bus (ksni on zbus, pure Rust: no GTK or AppIndicator library, so the full
  binary still runs headless and in Docker); on Windows and macOS `tray-icon` + `muda` on a
  `tao` event loop. `mokuro-bunko` with no arguments starts the app: in a desktop session
  the tray (nothing set up: the first screen, in Bunko's window where it has one, §8, else
  in the browser), headless what is configured
  (`serve`, `processor serve`, both) or `setup` (PACKAGING.md §1). Windows ships the program
  twice from one build: `mokuro-bunko.exe` (the app, GUI subsystem: no console window) and
  `mokuro-bunko-cli.exe` (console, for terminals). On macOS the app's main program is
  `mokuro-bunko`. The lite build has no tray.

## 2. Control API (contract — streams G2/G3 code against this)

All JSON. `GET /control/status`:

```json
{ "role": "processor|server|gui", "version": "0.7.0", "name": "gpu-box",
  "state": "working|idle|installing|paused|pausing|connecting|disconnected|error|setup",
  "pause": {"mode": "after_volume|now|null", "until": "ISO-8601|null", "reason": "user|schedule|null",
            "since": "ISO-8601|null"},
  "library": {"url": "...", "connected": true, "queue_pending": 12, "error": "...|null"},
  "current": [{"volume": "Series/Vol 01", "engine": "hayai-nova", "precision": "bf16",
               "device": "gpu:0 RTX 4090", "pages_done": 37, "pages_total": 196,
               "pages_per_second": 4.2, "eta_seconds": 38}],
  "stats": {"today": {"volumes": 3, "pages": 512, "busy_seconds": 900},
            "total": {"volumes": 41, "pages": 7310},
            "rate_pages_per_minute": 252, "gpu_busy_percent": 71, "cpu_cores_busy": 6.5},
  "backend": {"pack": "torch-cu130-2.13.0", "devices": ["gpu:0 RTX 4090 sm_89"]},
  "problems": [{"severity": "warn|fail", "text": "...", "hint": "..."}],
  "urls": {"dashboard": "/app/dashboard", "library": "https://...", "logs_dir": "/path"},
  "managed": false, "can_pause": true,
  "update": {"state": "idle|available|waiting|downloading|installing|restarting|updated|failed|blocked",
             "version": "...", "from": "...", "message": "...", "auto": false, "since": "ISO-8601"},
  "install": {"state": "running|done|failed|missing", "stage": "checking|waiting|downloading|unpacking|libraries|installed|models|done|failed|missing",
              "percent": 42, "done_bytes": 0, "total_bytes": 0, "variant": "cu130", "pack": "...",
              "message": "...", "needs_owner": false, "action": "..."} }
```

(`update` and `install` are null when the instance has nothing to say: §4. Stage
`installed`: the pack is in place, models next; `missing` comes with state `missing`,
automatic installs off.)

- `POST /control/pause {"mode": "after_volume"|"now", "until": ISO-8601|null}` → 200 status.
- `POST /control/resume` → 200 status.
- `GET /control/events` (Server-Sent Events): a `status` event on every change, at most 2/s;
  the tray and dashboard use it (polling `status` every 2 s is the fallback).
- `POST /control/stop` (managed instances only: the tray's Quit).
- `POST /control/ocr-install`: start (or retry) the background OCR backend install
  (202 `{installing, status}`; 409 when the instance has none).
- `/app/...` serves the local pages (§1); `/app/api/...` their backend: the first
  screen's server start, the processor's pairing, test and settings, hardware, logs, and long
  work (install-ocr, models, doctor, update apply, …) run as this executable in a child
  process and streamed over SSE (`gui/jobs.rs`).

**As built (stream G1; additions to the contract above, all backward compatible):**

- Crate `bunko-control` (`crates/bunko-control`): `types` (the JSON above, `.control.json`,
  `read_control_file`, `read_private_file`; no features, what the tray links with
  `default-features = false`),
  `pause`, `activity`, `control::Control`, `http::{ControlListener, ControlServer}`.
  Integration: `Control::new(ControlConfig::new(role, name, VERSION, &storage))` →
  `ControlListener::bind()` → `listener.serve(control, Some(gui::app(role, listener.token(),
  listener.login_codes(), config_path, processor_config)))` → `server.shutdown().await` on
  exit. `serve` and
  `processor serve` do this through `crates/mokuro-bunko/src/control.rs`.
- Extra status fields: `pause.since` (when the pause began), `library.error` (why a
  processor is not connected: login refused, unreachable), `managed` (stop allowed),
  `can_pause` (false on the `gui` role and on a server that reads no OCR itself — lite build,
  `local_processing: false`; `POST /control/pause` there is 409). A refused login is `state`
  `error` only briefly: `processor serve` then exits with code 1 (a supervising tray
  restarts it); the refusal stays in its status file (`refused`) and log.
  `stats.today.busy_seconds` sums the processing time of
  the volumes finished today; `today` resets at local midnight; counts persist in `<storage>/.stats.json`.
  `gpu_busy_percent` / `cpu_cores_busy` come from the bench utilisation sampler (sampling
  every 5 s, started on the first status read); `problems` are the doctor's WARN/FAIL rows
  (backend pack, disk, failing volumes), re-run every 2 min.
- `POST /control/pause` body also takes `"reason": "user"|"schedule"` (default user); a past
  `until` or a malformed one is 400. Pausing while paused keeps `since` and takes the new
  `until` (none when omitted) and `reason`; the mode can go from `after_volume` to `now`,
  never back. Times come back whole-second RFC 3339 UTC.
- `GET /control/events`: `event: status`, `data: <status JSON>`; one at connect, then on
  change (at most one per 500 ms, identical statuses not repeated), and a refresh every 5 s
  (rates, ETA); the stream ends when the instance shuts down.
- `POST /control/stop`: 202 and the instance shuts down cleanly when it was started with
  `MOKURO_CONTROL_MANAGED=1` (the tray sets it on what it starts); 409 otherwise.
- `POST /control/login-code` → `{"code": "<32 hex>", "expires_in": 300}`: a sign-in code
  for `GET /app/login?c=<code>&next=/app/...`. Bearer only (the cookie is refused: 401, so a
  page cannot mint codes). A code works once, for 5 minutes; at most 64 wait (minting more
  drops the oldest). `/app/login` uses it up, sets the cookie `bunko_control_<port>` (value:
  the token; HttpOnly, SameSite=Strict, Path=/) and redirects 303 to `next` (under `/app/`
  only); a wrong, used or expired code is 401. `?t=<token>` is not accepted.
  `ControlServer::login_url` mints a code in-process (what `gui` opens); the tray asks for
  one and opens the link; the app's "open its dashboard" link for another instance is
  `/app/api/instances/{server|processor}/dashboard`, which asks that instance for a code
  with its bearer token and redirects to its login, so the token never appears in a URL
  or page script; the browser gets it only as that instance's HttpOnly login cookie.
- Auth: `Authorization: Bearer <token>`, or the login cookie (`bunko_control`, or
  `bunko_control_<port>` as `/app/login` sets it); the `Host` header must be a loopback
  name (DNS-rebinding guard) and a cookie-authenticated POST must carry our own `Origin`
  (CSRF). Wrong/missing token: 401; foreign Host/Origin: 403.
- `urls.admin` (0.8): a library server whose pages are the app's (§8) names their path
  on its control listener (`/app/library/`); then `urls.library` and `library.url` are
  null (it has no web address yet). Absent: the admin panel is `<library>/_admin`.
- A restart of `serve` (an update, a setup or library change) keeps its listener's port
  and token: it writes `<storage>/.control-resume.json` (0600: role, port, token, time)
  as it stops, and the next start takes it (once, within 2 minutes, same role, owned by
  this user) and listens on that port with that token, so a page signed in by its cookie
  stays signed in. Taken but stale or of another role: removed and ignored.
- `.control.json` also carries `url` (`http://127.0.0.1:<port>`) and `managed`. Readers
  build addresses from `port` (always `http://127.0.0.1:<port>`), never from `url`, and
  ignore a file that is a symlink, not owned by the user, or group/other-accessible (Unix).
  `gui` writes its file into the server's storage, else the processor's, else (both taken)
  a private per-user directory: `$XDG_RUNTIME_DIR/mokuro-bunko-gui` on Linux when set,
  otherwise `<local data dir>/mokuro-bunko/gui`, created 0700 (never the shared temp dir). A live
  owner's `.control.json` is never overwritten, except that `serve` / `processor serve` take
  over from a `gui` (setup) instance. A second `serve` runs on without the control API
  (`Control API not started: …` in its log), a second `processor serve` exits because the
  storage is locked, and a second `gui` on a storage with a live `gui` exits with an error.
  `processor serve` only starts the control API when it holds the storage lock.
- `MOKURO_CONTROL=off` disables the listener on `serve` / `processor serve`.
- Admin `/_admin/api/processors`: each machine gains `"pause": {"paused": true, "until":
  "...|null", "reason": "...|null"}` or `null`; the admin panel shows "paused until HH:MM".

## 3. Pause semantics (processor and server-local OCR)

- **after_volume**: stop claiming new volumes/sessions; running volumes finish and upload.
  State `pausing` until idle, then `paused`.
- **now**: cancel running sessions locally; tell the library the claims are released so the
  volumes requeue at once (not after lease expiry); state `paused` within seconds.
- **until**: optional; the pause lifts itself at that time (tray presets: 1 h, until tomorrow
  08:00 local). Pause state persists across restarts (`<storage>/.pause.json`).
- **Protocol v3 additions** (both 0.7, additive): processor → library event
  `Availability {paused: bool, until: Option<String>, reason}` (the scheduler stops offering
  work to a paused processor and the admin panel's processor list shows "paused until …");
  processor → library `Released {claims: [...]}` (requeue now, no failure recorded). Library
  → processor nothing new. An admin can see but not override a processor's own pause.
  As built: wire forms `{"event":"availability","paused":true,"until":...,"reason":...}` and
  `{"event":"released","claims":[...]}`; `RegisterRequest.availability` (optional) lets a
  processor that restarts paused say so before it is offered anything. While paused a
  processor answers a `volume` op with `released` and an `open_session` with `exit`, and a
  bench with a fatal "paused by its owner" (the server also refuses to queue a bench on a
  paused machine: 409). A session that ends because of the pause is not blamed (no strike,
  no start-failure backoff).
  `reason` is also `installing`, `update` or, since 0.8, `no-ocr` (the processor's OCR
  does not start: PROTOCOL.md "Lifecycle" 9), a `fail` problem of the processor's
  own `GET /control/status` too, or `replacing` (a new OCR worker takes over; nothing is
  wrong). The admin panel shows the last as "Replacing OCR worker", and a benchmark asked
  for meanwhile is queued.
- Library server with local OCR: the same pause applies to its OCR worker (told at
  each start and at every change; while no worker runs, the server announces it for
  the worker).

## 4. Setup and settings: where each thing lives

Flows (the first screen asks the purpose once; a machine can be both):

1. **Library server** (Add OCR to my manga, or Host a library for
   readers): the first screen starts the server with Bunko's default folder (port 8080 or
   the next free one; the tray runs it from then on), and the page moves to the server's
   own wizard at the step after the purpose (§1): where the library lives, then for
   hosting the admin account, who may join, remote access
   (tunnel / Dynamic DNS / HTTPS / CORS: the `ssl`, `tunnel`, `dyndns`, `config
   cors-add` commands), OCR on this machine. From then on everything is in the admin
   panel: Settings, Status (→ Updates), Connectivity, This server. Docker, a NAS or a
   headless box start at `/setup` the same way, with the setup code.
2. **Processor**: the pairing page: library URL, login (user/password), connection test,
   name and public name, volumes at once, archive RAM, working folder, the library's
   certificate (TLS verify), the opt-in "Update this processor automatically when its
   library updates" (unchecked; `processor.auto_update`, CLI `--auto-update`) — today's
   `processor setup` — and the OCR choices (pack, a folder to install from, no models).
   Saving writes processor.yaml and adds the processor to tray.json, starting the tray if
   none runs, and waits up to 25 s for the processor's control file; with no tray
   (headless), or when the tray has not started it by then, the page starts `processor
   serve` itself and waits up to 60 s for its first status. It waits for the process, not
   the connection, then moves to the processor's dashboard; its OCR backend installs in the
   background meanwhile.
3. **Starting with the machine**: the tray's **Start at login** checkbox (the tray then
   starts what `tray.json` lists). No page installs a service: `processor service
   --install`, `install.sh --systemd` / `--autostart` and `install.ps1 -Startup` stay
   commands.

**Settings** cover every CLI command and flag. The mapping lives in
`docs/rust-port/GUI-COVERAGE.md` (command/flag → the server's pages, a local page, a tray
item, or an explicit "CLI-only because …"), and a test (`gui::coverage`) walks the clap
command tree and fails if a flag has no row, or a row links a page, admin tab or tray item
that does not exist. What concerns the library server is on its own pages (setup, the
admin panel's tabs including This server); what is local to a processor is on
`/app/settings` (processor.yaml, OCR pack and models, logs, doctor, updates). Styling
reuses `web/_static/shared.css`; no front-end framework or build step (plain JS like the
existing pages).

**Automatic updates** are opt-in and off by default. The library server's `update.auto`
is the admin panel's Updates card switch (`POST /_admin/api/update/settings`); an install
that cannot update itself (Docker, a package manager) shows one line saying how to update
instead. The processor's `processor.auto_update` (in processor.yaml) is a checkbox on the
pairing page, in Settings → Processor and in Settings → Updates. `update.public_key` is
never settable from a page. The dashboard shows `status.update` as one line: "Updating to
X…" (waiting, downloading, installing, restarting), "Updated to X (from Y)", or "Update
to X failed: … — will retry"; a `blocked` update (needs the owner) is a problem in the
Problems panel instead.

**The tray follows its own update** (`crates/bunko-tray/src/selfupdate.rs`, 0.7.2). The
instances exec into the updated executable; the tray is a separate process. Every 30 s
it compares its executable with the file it started from (size, time, and inode on
Unix); a replaced file is asked `--version`, and only a newer release counts (equal or
older: nothing; a rollback is the updater's). Then the tray waits until every instance
it runs (its children and adopted ones, not services or other processes) is idle: not
reading a volume, installing, mid-update or measuring. An instance that reads volume
after volume is never idle by itself, so the tray asks it to pause after its current
volume (`reason: schedule`, `until` two hours out, so it lifts by itself if nothing
else does; a pause someone else made is left alone) and the menu says "Restarting the
tray for X after the current job". Once idle the tray stops them as Quit does, writes
the pauses it made to `.tray-resume.json` next to `.tray.lock`, and restarts with
`bunko_update::restart` (exec on Unix; on Windows a new process, the lock released
first). The new tray starts its instances as at login and lifts exactly those pauses
(their `until` must match). A tray older than 0.7.2 cannot do this: it needs one Quit
and start by hand.

**OCR backend install** (`status.install`, 0.7): `serve` and `processor serve` install a
missing OCR backend in the background (`crates/mokuro-bunko/src/ocr_install.rs`). The
dashboard's "OCR backend" panel shows the stage, a progress bar and the bytes while it
runs, and on a failure (or `missing`: automatic installs off) the message with a Retry /
Install button (`POST /control/ocr-install`); the admin panel shows the same in This
server and in Processors. While it runs, an instance that would
otherwise be `idle` has `state: "installing"` (a connection problem, a pause or a
running volume still win): the dashboard's state reads "Installing OCR backend", the
tray's status line "Installing OCR backend: NN%" (under another state it is a line of
its own), and the doctor's "no backend pack" problem is left to the install. A failure
is a `fail` problem (`kind: "ocr-install"`), so the icon asks for attention. The
server's setup applies its OCR step's choice itself; the processor's pairing page saves
its OCR choices (`<backends>/.install-request.json`, used by the next background
install) and starts the processor; as soon as it serves, the browser moves to its
dashboard, signed in through a single-use code from its control API, and the `gui`
process exits: from then on the processor's dashboard (serving, the install's progress,
"OCR ready") and the tray report on it. The first-run benchmark shows as
`library.activity` ("Measuring <engine>'s speed on <machine>…") only in the library
server's status (its tray line, remote processors' benchmarks included), not on a paired
processor's dashboard.
When a tray runs, what the first screen or the pairing page starts is handed to it
(tray.json; a running tray picks up added roles, and adopts an instance started for it
with `MOKURO_CONTROL_MANAGED=1`), so the tray's Quit stops it.

## 5. Tray

Menu (state-dependent), as built in `bunko-tray`'s `model.rs` and `app/{sni,native}.rs`:
- A greyed "Mokuro Bunko <version>" line.
- Status line(s): role + state (e.g. "Working: Dr Stone 01 · 37/196 · 4.2 p/s",
  "Paused until 18:00", "Idle — 0 in queue", "Can't reach library"), plus "Installing
  OCR backend: NN%" while the background install runs.
- **Statistics ▸** today (volumes, pages), total, current rate, GPU busy, CPU, backend.
- **Pause after this volume**, **Pause now**, **Pause for 1 hour**, **Pause until tomorrow
  08:00**, **Resume** (only the applicable ones enabled).
- **Finish setup…** resumes an unfinished library. For personal libraries,
  **Open OCR queue** opens the live queue and **Open settings** opens the
  Overview page. Use **Setup wizard** to review an existing setup. The desktop app serves both through its control host.
  Hosted libraries use **Open admin panel** and **Open library** for the
  admin page and reader site. **Open processor** opens the processor status
  page when a processor is running. **Set up…** opens setup when idle.
- **Start at login** (checkbox), **Quit** (stops instances the tray started; a
  system-service instance keeps running and the item says so).
Icon states: idle, working, paused, attention (problem).
Supervision: the tray starts `processor serve`/`serve` as a child when `tray.json` lists
the role and no instance is up; restarts it on crash with backoff; never starts a second
instance when a service-managed one is running.

**As built (stream G3, `crates/bunko-tray`; since 0.7.0-beta.3 run as `mokuro-bunko tray`):**
- Discovery: `.control.json` (read with the same lenient types as `bunko-control`'s wire
  types; `tests/contract.rs` checks them against the real ones) in, in order: `--storage DIR`
  (repeatable), portable `data\`, `$MOKURO_STORAGE`, the storage of `$MOKURO_CONFIG` / the
  default `config.yaml` / the configs named by service files (systemd units, launchd plists,
  Windows Startup `.cmd`), the server default storage, the processor configs' storage, the
  processor default storage, `gui`'s private fallback (`$XDG_RUNTIME_DIR/mokuro-bunko-gui`
  on Linux, else `<data>/mokuro-bunko/gui`), and (Linux) `/var/lib/mokuro-bunko/storage`.
  On Unix a control file that is a symlink, not the user's, or group/other-accessible is
  ignored (Windows makes no such check).
  Rescanned every 3 s; a control file counts once `GET /control/status` answers. Each
  instance is followed by SSE, else polled every 2 s; 3 failures in a row drop it.
- **Tray-managed running is `tray.json`** next to `config.yaml` (`~/.config/mokuro-bunko/`,
  `%LOCALAPPDATA%\mokuro-bunko\`; portable `data\tray.json`):
  `{"managed":[{"role":"server"|"processor","args":[...]}],"notifications":false}`. Without
  `args`: `serve`, or `processor serve --config <default processor.yaml>`. `install.ps1`
  writes `{"managed":[{"role":"server"}]}`. The tray starts its instances with the
  tray's own program (on Windows the app `mokuro-bunko.exe`, so no console window). The
  first screen's library choices and the processor's pairing page write their role's entry
  (the server's without `args` for the default config, else `["-c", <config>, "serve"]`;
  the processor's with `--config <its processor.yaml>`) and start the tray when none
  runs; a running tray picks up an added role. The tray's **Start at login** checkbox
  writes its login item (below). With no `tray.json`, no instance and no config at all,
  the tray opens the first screen once: in Bunko's window where it can (§8: `gui --no-browser`,
  then `/app/` signed in, through the window as any page; the browser with a fresh code
  if the window cannot show it), else `gui --open /app/`, which opens the browser.
- Supervision: children get `MOKURO_CONTROL_MANAGED=1` (so `POST /control/stop` is allowed) and
  `MOKURO_LAUNCHER=tray` (after an update, on Windows the child exits 75 → restarted at
  once, never counted as a crash; on Linux/macOS it execs the new program in place, same
  pid, verified with a tray-run server 0.7.0-alpha.1 → alpha.2 and a rollback); console output goes to
  `<logs>/tray-<role>-console.log`, named to the child in `MOKURO_CONSOLE_LOG` (the child then
  logs only warnings there, and everything while its `server.log` cannot be written). Backoff 1, 2, 4 … 60 s, reset after 60 s up. A role is
  not started while an instance of it answers or `systemctl [--user] is-active` /
  `launchctl print gui/<uid>/<label>` says its service runs. Quit: `POST /control/stop`, then
  SIGTERM, then kill after 30 s. Linux children get `PR_SET_PDEATHSIG(SIGTERM)`, so a tray
  that dies does not leave an unowned processor running.
- Menu as above; a `fail` problem puts the first one on its own line ("✖ …") and turns the
  icon to attention. Pause items follow `can_pause`; the timed pauses send `mode: "now"` with
  `until`. Library and queue shortcuts open the server’s own URLs (the admin signs
  in there); for a server whose pages are the app's (`urls.admin`, §8) they and Sign in
  again… open those pages through its control host, signed in. Open processor opens the processor's `/app/dashboard` and Set up… the first
  screen `/app/`, each through an instance's control host (`POST /control/login-code`, then
  `/app/login?c=<code>&next=…`), else `mokuro-bunko gui` as on a first run (above).
- One tray per user and data folder: `.tray.lock` sits in the tray's log folder, so a
  portable copy or a tray with another `MOKURO_STORAGE` runs alongside. Logs:
  `<server storage>/logs/mokuro-bunko-tray.<date>.log` (`$MOKURO_STORAGE` or the default;
  portable `data\logs`); when that cannot be created, `<config>/mokuro-bunko/logs`, then
  `$XDG_RUNTIME_DIR/mokuro-bunko-tray` on Linux (never `/tmp`) or
  `<temp>/mokuro-bunko-tray-<user>` on Windows and macOS.
  Start at login: `~/.config/autostart/mokuro-bunko-tray.desktop` (`Exec=<mokuro-bunko> tray`),
  LaunchAgent `io.github.gnathonic.mokuro-bunko-tray` (the app's `mokuro-bunko`, `tray`), or
  Startup `Mokuro Bunko.lnk` (→ `mokuro-bunko.exe`).
- Linux: the icon is a pixmap per state (idle, working, paused, attention with "!"), and
  the SNI status is `NeedsAttention` with the attention icon; a left click opens the menu.
  Started before the panel (at login) it waits for the StatusNotifierWatcher. SIGTERM
  quits it as the menu's Quit does (its supervised instances stop cleanly).
- Automatic updates (opt-in, `status.update` / `problems[].kind == "update"`):
  - Status lines: `waiting`/`downloading`/`installing`/`restarting` show "Updating to X…"
  (waiting: "… (after the running volume)") in place of the state; `updated` adds
  "Updated to X" for 15 minutes after `since`; `failed` adds "⚠ Update to X failed — will
  retry". `fail` problems keep driving the attention icon and the "✖ …" line.
  - Restart grace: the tray remembers each role's last answered status. If the instance
  then stops answering, leaves discovery or its supervised slot is restarting (Windows
  exit 75; on Unix the instance exec()s and its control port/token change) while that
  status said `installing`/`restarting` less than 3 minutes ago, the menu says "Updating
  to X…" with no "not responding", no "stopped (exit code 75)" and no attention icon.
  After 3 minutes it is treated as an ordinary failure again. (`autoupdate::restart_grace`.)
  - Notifications: a `fail` problem of kind `update` raises ONE desktop notification
  ("Mokuro Bunko needs you", body = text + newline + hint) per distinct (role, text); it
  is repeated only if the problem goes away and comes back. These are "action needed"
  alarms and fire regardless of `tray.json`'s `notifications`. Linux: freedesktop
  `Notifications.Notify` through `gdbus call --session` (critical urgency; arguments are
  separate argv entries, GVariant-quoted), else `notify-send -u critical`, else a warning
  in the log. macOS: `osascript display notification`. Windows: a toast through
  `powershell -NoProfile -NonInteractive -WindowStyle Hidden` (Windows.UI.Notifications,
  the PowerShell AppUserModelID, no console window) -- **unverified on a real Windows
  machine**. Spawned off the UI thread; `launch::notify` (rate-limited, macOS only) is
  unchanged.
- Other notifications (library unreachable, OCR failure, update available; the
  `notifications` switch): not built. The menu has no update check of its own: the
  admin panel's Updates card and the processor's Settings → Updates have it.

## 6. Packaging

- Windows zip/installer: `mokuro-bunko.exe` (the app, GUI subsystem) and
  `mokuro-bunko-cli.exe` (console); the Start-menu "Mokuro Bunko" shortcut and
  `install.ps1 -Startup` start `mokuro-bunko.exe`.
- macOS: `Mokuro Bunko.app` (LSUIElement agent) whose main program is `mokuro-bunko`,
  sealed ad hoc; not notarized (quarantine note as today); the LaunchAgent starts its tray.
- Linux x86_64 full: `.desktop` entry + autostart entry (`mokuro-bunko tray`) + hicolor
  icons; `doctor` checks the session bus and a StatusNotifier host (GNOME: the
  AppIndicator extension).
- Docker: no tray (unchanged). Licence notices updated for the new crates.

As built: PACKAGING.md §1 "Desktop tray" (the tray is the `tray` feature of the program
since 0.7.0-beta.3: the archive layout per target, the Windows app + cli pair, the `.app`
bundle, xtask `--no-tray` for the lite and Docker builds, licences, install scripts, and
what `mokuro-bunko update` replaces besides the program).

## 8. The library server's pages in the desktop app (0.8, `admin.in_app`)

**Owner decision (2026-12-07):** a desktop install that does not host readers serves no
admin web page: its setup wizard and admin panel are internal, shown by the app through
its private control channel. Preferred in a window of Bunko's own (an embedded web
view); where that hits a real snag, the same pages in the user's browser through the
same channel. Docker, a NAS, a server run from a terminal and any install that hosts
readers keep the web admin with a password.

**Which servers.** `admin.in_app: true` in the server's config, which the first screen
writes when it makes a library server. At each start the server decides
(`accounts::local::app_interface`): the pages are the app's, and the network port stays
closed, while readers are not served or no active admin account with a password exists.
Otherwise it hosts as any server does. Without `admin.in_app` nothing changes.

**The channel.** `bunko_server::app::app_pages` is the wizard (`/setup...`), the admin
panel (`/_admin...`), the queue's status (`/queue/api/status`) and `/_static/`, the same
handlers and files as on the network port. The binary mounts it on `serve`'s control
listener at `/app/library/` (`gui::library_page`): behind the control guard (loopback
`Host`, the token as bearer or cookie, a cookie-signed change from the listener's own
origin), the prefix stripped (the pages' relative URLs and `<base href>` work as under a
sub-path proxy), and every request marked `accounts::local::InApp`, a request extension
that nothing on the network port sets. The trust rule (one doc comment on `InApp`):
whoever holds the control token, in the 0600 `.control.json` of the user that runs
Bunko, is the owner. A marked request is an admin with no account (`RequestCtx::in_app`,
acting as `(desktop app)` in logs and the audit trail) for the admin API, and "this
computer" for the setup gate (no code), Browse… and the cloud sign-in's loopback flow.
Pages get `<meta name="mokuro-in-app">`; `/_static/nav.js` then sends no
`Authorization` and shows no site links. `/app/library/` leads to the wizard while setup
is owed, else to the admin panel. While the pages are not the app's (a hosting server)
every path there answers 410 with the web address of the admin page.

**The network port** is not bound in this mode (`app::serve_router_with` waits on
`Core::network`); the main router also answers 404 to everything while the mode holds.
Nothing else needs it: the OCR worker talks over pipes, the cloud sign-in's loopback
redirect has its own listener (bunko-remote), the tray and the first screen use the control
listener (`/control/status` instead of `/api/health`), and a second machine as a
processor belongs to hosting.

**Setup in the app.** **Add OCR to my manga** makes no admin account,
moves no listen address and restarts only for a cloud library (the control listener
keeps its port and token across it, §2): readers off, registration disabled,
`admin.in_app` set. **Host a shared library** asks for the admin password (no
account without one is made through the app); with readers, the network port opens
(bound before the account is made: a port in use changes nothing) and the page says the
admin page is now `<web address>/_admin`. When switching a personal library to **Host a shared library** in the setup wizard, the app asks for a password if needed, creates the `admin` account and opens the port the same way. The response includes `web_admin` so the wizard can link to the new admin page. What else would open Bunko
(registration, Dynamic DNS, a tunnel) is refused to the app's owner until then.

**The passwordless admin** stays only for a server run from a terminal on a machine
with a browser (`serve` on loopback, `accounts::local`): its tokens are honoured per
request only while Bunko is closed to others, opening paths refuse it ("set a password
first") and, done by an admin with a password, sign it out at once; its own-origin check
is exact (scheme, host, port).

**Bunko's own window (built, 0.8):** the tray shows these pages, and every other
`/app/` page it opens (a processor's dashboard, the first screen), in a window of the
app, `mokuro-bunko-window` (crates/bunko-window: `wry` 0.57 on the tray's `tao` 0.37).
A first run (nothing set up) and "Set up…" with nothing running show the first screen
there too: the tray starts `gui --no-browser` when the window is usable (the helper
beside the program, of this release: the test below) and opens `/app/` on it once the
monitor sees it answer (at most 60 s, else the menu says the setup app did not answer);
the first screen's hand-over to the server it started stays in the window
("In the window" below).
**Fallback route:** where the window cannot open, the same page opens in the system
browser with a fresh single-use sign-in code, as before.

What ships where:

| download | the window | its web view |
|---|---|---|
| Windows zip | `mokuro-bunko-window.exe` beside `mokuro-bunko.exe` | WebView2 (evergreen runtime of the system) |
| macOS disk image | `Mokuro Bunko.app/Contents/MacOS/mokuro-bunko-window` | WKWebView |
| Linux x64 (full) | `mokuro-bunko-window` beside `mokuro-bunko` | WebKitGTK 4.1 + GTK 3 of the distribution |
| Linux arm64 server, lite, Docker images | none (the browser) | |

A separate program, not part of `mokuro-bunko`: WebKitGTK linked into the main program
would stop it from starting where there is no GTK (servers, Docker), which the tray's
D-Bus design avoids. Its crate builds without a web view by default (what `cargo
build/test --workspace` and the workspace CI jobs build: that program checks its input
and exits 3); `--features webview` makes the real one (`xtask dist --window`).

**The contract** (`bunko_tray::window`, `bunko_window` lib.rs):
- The tray starts the helper beside its own executable (`window::helper_beside`) with
  the page's signed-in address as one line on standard input; never on the command
  line, which other local users can read. The helper accepts only
  `http://127.0.0.1:<port>/app/...` or `http://[::1]:<port>/app/...` (an explicit port,
  no user name) and never logs the address or the code (log lines name the origin).
- The tray keeps standard input open. The next page is one more line: the open window
  shows it and comes to the front (`Shown::Reused`). The tray is one per user (its
  lock), so there is one window per user. A write that fails (the helper is gone)
  starts a new one.
- Standard input closing closes the window: the tray quitting (Quit closes it
  explicitly) or restarting into an update closes it too; closing the window (exit 0)
  leaves Bunko running.
- Exit codes: 0 the window closed; 1 an error after it opened; 2 no or a wrong address;
  3 no web view (no display, no GTK, no WebView2 runtime, a build without one). The
  helper decides 2 and 3 before any window, in well under two seconds (measured: 0.03 s
  for a wrong address; `tests/cli.rs` checks under 2 s).
- The tray treats any non-zero exit within `launch::EARLY` (10 s) of the start as "it
  could not show the page" and opens the page in the browser with a fresh code (the
  helper's last stderr line, redacted, goes to the tray's log). A helper that is
  missing or does not start at all: the browser at once.
- Before it starts a helper the tray asks it `--version` (`mokuro-bunko-window
  <version>`, answered before any display or web view is looked for) and starts it
  only when that is the tray's own release (`Window::helper_is_ours`, asked once per
  file: the answer stands until the file is replaced); any other answer, or none
  within 10 s, is the browser at once. So a helper of another release never runs
  against this contract: one an update could not replace, one copied in by hand, or
  the new one an update installed while this tray still runs the release it replaced
  (until it restarts into the update). The window that is open already is this tray's
  own and keeps taking pages.

**In the window:**
- One window titled "Mokuro Bunko", the app icon, 1180x760 logical pixels by default
  (minimum 640x480); size, position and maximized state are kept in `window.json`
  beside the tray's `tray.json` (`<config>/mokuro-bunko/`, the portable zip's `data\`),
  a position used again only while the window's title bar would be on a monitor that
  is there.
- Only the origin of the last address the tray gave loads in it
  (`policy::decide`). A navigation or new-window request to any other `http`/`https`
  address (a Google or Microsoft sign-in, MEGA, documentation, Mokuro Reader, the web
  admin page, the library's own web address on another port) is cancelled in the view
  and handed to the system browser (`open`, as the tray's links); `mailto:` too;
  anything else (`file:`, `data:`, `javascript:`, `blob:`) is refused.
- One exception, the **hand-over** (`policy::is_hand_over`): the sign-in address of
  another control listener of this computer, an address the tray could have given on
  standard input whose path is `/app/login` with a sign-in code (`c=`, 32 hex digits),
  is shown, and its origin becomes the window's home from then on. The first
  screen's library choices (`?page=setup&purpose=…`: the wizard after its purpose
  question), the pairing page's move to the processor's dashboard and the overview's
  library link all reach it the same way: the page goes to
  `/app/api/instances/<role>/dashboard` on its own listener, which redirects to the
  started instance's `/app/login?c=…&next=…` on its control listener. Any other page of
  another port still goes to the browser, and so does the old home once the window
  moved on (the setup app exits a few seconds after the hand-over; nothing reloads
  it). The reasoning (what this lets a page do, and why a check by the tray is not
  used) is the doc comment of `is_hand_over`.
- The other hand-overs: the wizard's Finish keeps the page on its listener (a restart
  for a cloud library keeps the control port and token, `.control-resume.json`), so the
  window stays on it. After a personal library starts hosting, the wizard shows a link to the web admin page, which opens in the browser
  (a new-window link); the window stays on that notice until the tray gives it another
  page or it is closed.
- A script the window injects first in every page (`src/shim.js`) replaces
  `window.open` with a stand-in tab: `window.open(url)`, and a tab opened empty whose
  `location` is set later (the wizard's and the Library tab's cloud sign-in: the tab
  is opened during the click so that pop-up blockers let it through, and pointed at the
  provider once the server names the sign-in page), both end as one message to the
  window, which hands the provider's page to the browser; the page keeps polling the
  server as in a browser. Links with `target="_blank"`, a middle click and
  Ctrl/Cmd-click go the same way; the web view's own new-window handler stays as the
  backstop and never opens a second window.
- The library folder field's **Choose folder…** (setup wizard, "Use another
  library…") asks the window for the system's folder dialog: `window.bunkoApp
  .pickFolder(start)` in the shim sends `{"pick_folder": {"start": "<the field's
  text>"}}`. Only a page of the home origin itself may ask (not `about:blank`, not
  another site's page); any other message shape is ignored, and one dialog is open at a
  time. The dialog is modal over the window and opens at the folder the text names
  (selected in its parent), else the nearest folder above it, else the home folder;
  never at a network share or device path (`policy::dialog_start`). The answer is a
  `bunko-folder` event with the chosen path (`null`: cancelled); the page puts it in
  the field and the server checks it as any typed path, so nothing from the dialog is
  trusted on its own. Linux uses GTK's `FileChooserNative` (the desktop portal where one
  is set up) on the window's main loop; Windows and macOS use rfd (IFileOpenDialog,
  NSOpenPanel). rfd's GTK 3 backend runs GTK on a thread of its own, which cannot share
  GTK with the window's, so it is not used on Linux.
- The context menu shows only in text fields and on selected text (cut, copy, paste).
  No devtools in release builds (`wry`'s `devtools` feature is off; debug builds have
  the inspector). The pages offer no downloads; a download is cancelled, one from
  another site goes to the browser.
- The web view's data (cookies of the control channel, local storage) is this copy's
  own. Windows and Linux keep it in `<data>/mokuro-bunko/webview` (the portable zip:
  `data\webview`): WebView2's user data folder (never beside the program), WebKitGTK's
  data folder. macOS has no data folder for a WKWebView: on macOS 14 and later each
  copy of Bunko gets its own store, named by a UUID made from that folder's path
  (`bunko_window::state::data_store_id`), which WebKit keeps under
  `~/Library/WebKit/<bundle id>/WebsiteDataStore/<id>`, not in Bunko's data folder;
  on older macOS every copy shares the app's one default store
  (`~/Library/WebKit/<bundle id>`, `~/Library/Caches/<bundle id>`).

**Per platform:**
- **Windows:** WebView2's evergreen runtime is part of Windows 11 and of an updated
  Windows 10. The helper asks for it first (`GetAvailableCoreWebView2BrowserVersionString`,
  through `wry::webview_version`) and exits 3 when it is missing. Release builds are
  GUI-subsystem programs (no console window); the tray starts it with
  `CREATE_NO_WINDOW` and reads its stderr through a pipe. The WebView2 loader is
  linked in (`WebView2LoaderStatic.lib` of Microsoft's WebView2 SDK, inside
  `webview2-com-sys`): no DLL to ship; its BSD-3-Clause text
  (`packaging/licenses/WebView2-SDK-LICENSE.txt`) goes into THIRD-PARTY-LICENSES.md,
  which the crate's own MIT licence would not show the licence check.
- **macOS:** the helper sits in the app bundle's `Contents/MacOS`, beside the program
  the tray runs, and is sealed with the bundle (`codesign --deep`). The bundle is an
  agent (LSUIElement: the tray has no Dock icon); the helper switches itself to a
  regular app while its window is open (a Dock icon with the bundle's icon, Cmd-Tab,
  a menu bar), because a WKWebView's copy and paste keys go through the Edit menu. The
  menu: Mokuro Bunko (Hide, Hide Others, Show All, Close Mokuro Bunko's Window), Edit
  (Undo, Redo, Cut, Copy, Paste, Select All), Window (Minimize, Close). Quitting it
  closes the window only.
- **Linux:** GTK 3 with WebKitGTK 4.1 (libsoup 3), X11 or Wayland as GTK picks (the
  web view goes in tao's GTK box, `build_gtk`, which works on both). `gtk::init` comes
  first so that no display is exit 3, not a panic. Built on Ubuntu 22.04
  (`build-linux-window` in release-build.yml: glibc 2.35, `libwebkit2gtk-4.1-dev`), so
  it runs on glibc 2.35+ with WebKitGTK 4.1 (Ubuntu 22.04+, Debian 12+, and other
  distributions as recent). The main program stays on manylinux_2_28 (glibc
  2.28), whose WebKitGTK has only the 4.0 API: the helper is built in its own job and
  `build-linux-full` adds it (`xtask dist --window-bin`). On an older system (Debian 11,
  Ubuntu 20.04, RHEL 8) or without WebKitGTK 4.1 the helper does not start (the dynamic
  loader refuses it: a non-zero exit at once) and the browser is used. The licence
  check lists the Rust crates (gtk-rs, webkit2gtk, soup3: MIT); WebKitGTK and GTK
  themselves (LGPL-2.1+) are the distribution's shared libraries, not in the archive,
  and THIRD-PARTY-LICENSES.md says so.

**Building and testing.** `cargo build -p bunko-window --features webview` (Linux:
`libwebkit2gtk-4.1-dev`); `cargo test -p bunko-window [--features webview]` (never opens
a window: the tests run without a display); ci.yml's `window` job runs clippy and the
tests with the web view on Linux, Windows and macOS. Debug builds only (never in a
release): `BUNKO_WINDOW_BROWSER_LOG=<file>` writes the addresses handed to the browser
(without their query) to the file instead of opening a browser, and
`BUNKO_WINDOW_TEST_JS=<file>` runs a script after every page load, whose
`window.ipc.postMessage(JSON.stringify({log}))` lines appear on stderr as `page: ...`.
The Linux end-to-end run (2026-12-08) used both under `Xvfb` in the build sandbox,
with `WEBKIT_DISABLE_COMPOSITING_MODE=1` and `WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS=1`
(WebKit's own bubblewrap sandbox cannot start inside the build sandbox's; for that
test run only, never set by the helper): the wizard rendered; OneDrive's sign-in page
went to the browser stub from the wizard's empty tab and again from a real click on
its "Open the sign-in page" link while the wizard kept polling; the folder setup
finished; a second address on standard input showed the four-tab admin panel in the
same window (one window, one helper process); `target="_blank"` links (scripted and a
real click), a same-frame link and `window.open` to other sites all went to the
browser stub with the panel still shown; a wrong address exited 2 in 0.03 s; closing
standard input exited 0 and wrote `window.json`, and a saved size came back.

**Updates** (`bunko_update::layout`). The in-app updater installs the programs of a
download, never its other files (licences, `run.bat`, `share/`): the program, on
Windows its `-cli` pair, on macOS the bundle's resources, and `mokuro-bunko-window`
beside the program (on macOS in `Contents/MacOS`), so the install keeps the programs a
fresh install of the new release has:
- The download has the window (`layout::unpack` takes it by file name, as the
  program): it is installed, or replaced, executable. Its copy is written beside its
  place (`.mokuro-bunko-window.new`) before the program changes, so a copy that cannot
  be written fails the update with nothing changed; once the program is replaced it is
  renamed into place. On Windows a window that is open has its file renamed aside
  (`mokuro-bunko-window.exe.old`; Windows lets a running program be renamed, not
  overwritten or deleted), keeps running the old file, and closes when the tray
  restarts into the update (the tray closes its standard input first); the `.old` file
  goes with the next update. If the rename fails all the same, the old window is taken
  away too: pages open in the browser until the next update.
- The download has none (the Linux arm64 server and lite builds, a release built
  without the window job): a window an earlier release left is removed, so no window of
  an older release stays beside a newer tray. The tray's version check would refuse it
  anyway (above); removing it keeps the install's files those of a fresh install.
- macOS: the bundle is sealed again after the update (`codesign --force --deep -s -`,
  ad hoc, the same command as `make-dmg.sh`), with the new window in it, so
  `codesign --verify --deep --strict` passes as on a fresh disk image.
- An automatic update keeps a copy of the window (`.mokuro-bunko-window.previous`) with
  the program's; a rollback puts it back, or removes the update's window when there was
  none before. A proven update deletes the copy.

**Updating from 0.7.** The updater of 0.7.12, which installs 0.8, cannot be changed: it
takes only `mokuro-bunko` (on Windows the `.exe` pair, on macOS the bundle's resources
outside `Contents/MacOS`) from the 0.8 download and ignores `mokuro-bunko-window` in it.
0.8 does not fetch the window afterwards (that would be a second download path outside
an update): a copy updated in place from 0.7 opens the app's pages in the browser, signed
in through the control channel as before, until the next update (0.8.1 or later)
installs the window; installing 0.8 afresh (the zip, `install.sh`, `install.ps1`, the
disk image) has it at once.

`wry` 0.58 needs `tao` 0.38 and gtk-rs 0.19: moving needs the tray's `tao` moved with it.

## 7. Streams and gates (how it was first built, 2026-10-04)

The first build had a `/app` setup wizard for the library server too, a start-up step and
a service install page; 0.7.0-beta.4 moved the server's setup and settings to its own
pages (§1) and dropped the rest.

| stream | owns | gate |
|---|---|---|
| **G1 control** | control API + `.control.json` in serve/processor/gui, pause state machine + persistence, protocol `Availability`/`Released` + scheduler + admin processor list, stats aggregation | unit + integration tests (pause after/now/until, requeue without failure, restart keeps pause, token required, loopback only) |
| **G2 web app** | `mokuro-bunko gui`, `/app` wizard + settings + dashboard pages and `/app/api`, GUI-COVERAGE.md + coverage test, install progress | Playwright end-to-end on the desktop for each flow (library, processor, OCR install, autostart) against real binaries; coverage test green |
| **G3 tray + packaging** | `crates/bunko-tray`, icons, menus, supervision, autostart, packaging in xtask/scripts/deploy | runs on Linux (KDE/GNOME+AppIndicator), Windows, macOS: screenshots of each menu state, pause/resume round trip against a real processor |
