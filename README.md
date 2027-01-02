# Mokuro Bunko

A self-hosted manga library server with WebDAV, built-in OCR processing, and multi-user support. Designed as a backend for [Mokuro Reader](https://reader.mokuro.app).

> [!NOTE]
> **0.7 is a rewrite in Rust.** It replaces the Python 0.5 line as a drop-in: the same `config.yaml`, database and library tree, the same reader-facing APIs. One native binary, no Python, OCR on the same libtorch 0.5.2 used (installed as a backend pack by `mokuro-bunko install-ocr`, for NVIDIA CUDA, AMD ROCm or the CPU) with Apache-2.0 models only, release packages for Linux, Windows, macOS and Docker, and one-click updates for self-managed installs (see [Updates](#updates)). Coming from 0.5.x? Read [docs/MIGRATING-0.7.md](docs/MIGRATING-0.7.md).

## What it does

- Serves a shared manga library over WebDAV so Mokuro Reader can connect directly
- Keeps the library on its own disk, in a folder you choose (the one Mokuro Reader's Local Folder uses), or in your own cloud storage (Google Drive, OneDrive, MEGA or any WebDAV server): it finds the volumes there, runs OCR and writes the results back next to them, with no server to host (see [Cloud library](#cloud-library) and [Local folder](#local-folder))
- Tracks per-user reading progress (each user gets their own progress files transparently)
- Compiles the reader's metadata files (`series.json`, `catalog.json`) server-side from the library itself, merging in client-submitted series facts (titles, links, tags), and recompiles within seconds of an upload
- Runs OCR automatically on uploaded manga with [hayai-nova](https://huggingface.co/JustANormalTinkerer/hayai-ocr-v2.5-nova) by default, plus optional extra OCR layers from PaddleOCR-VL (`paddle-manga`) and PP-OCRv6 (`ppocr-manga`, which also reads scanned novels)
- Can hand OCR to a stronger computer: a remote processor logs in to the library and works the queue, and each volume goes to whichever machine will finish it first
- Manages users with role-based permissions (anonymous browse, registered, uploader, editor, inviter, admin)
- Provides a web catalog for browsing the library (display-title language options, sorting, genre filters and ratings fetched from AniList/MAL for linked series, no API key required) plus an admin panel for user, config and OCR management
- Checks for new releases (signed) and shows them in the admin panel; self-managed installs update themselves by default (or in one click), Docker and package installs get a notice (see [Updates](#updates))
- Asks search engines and crawlers to stay out (`X-Robots-Tag: noindex` on every response, deny-all `robots.txt`)

See [CHANGELOG.md](CHANGELOG.md) for release history and [ROADMAP.md](ROADMAP.md) for what comes next (0.9 streaming, 1.0 books).

## Download

**[Latest release](https://github.com/Gnathonic/mokuro-bunko/releases/latest)**: the table at the top of its notes links the file for your system. Older versions and any pre-releases are on the [Releases page](https://github.com/Gnathonic/mokuro-bunko/releases).

Or in one line:

```bash
# Linux (x64 or arm64; checks the release signature when OpenSSL 3 is installed)
curl -fsSL https://raw.githubusercontent.com/Gnathonic/mokuro-bunko/main/scripts/install.sh | sh
```
```powershell
# Windows
powershell -c "irm https://raw.githubusercontent.com/Gnathonic/mokuro-bunko/main/scripts/install.ps1 | iex"
```
```bash
# Docker (`:latest-lite` for the server only)
docker pull ghcr.io/gnathonic/mokuro-bunko:latest
```

These take the latest release; for a specific version, use the script of its tag with `--version` (`-Version`), e.g. `curl -fsSL https://raw.githubusercontent.com/Gnathonic/mokuro-bunko/v0.7.0/scripts/install.sh | sh -s -- --version 0.7.0`, or the image tag `:0.7.0`.

## Editions

There are two editions of the same `mokuro-bunko` executable; each platform's release download is one of them (lite on x64 only as the Docker image):

| Edition | Contains | Use it for |
|---|---|---|
| **full** | The server, WebDAV, catalog, admin panel, local OCR, the `processor` command and the desktop tray (which never starts in Docker). | Windows, macOS (Apple silicon), Linux x64, the Docker `:latest` image. |
| **lite** (server) | The server without OCR engines: OCR comes from **remote processors**. A static binary; idles around 16 MiB of RAM in Docker. | Linux arm64 (Raspberry Pi, NAS), the Docker `:latest-lite` image, a 1 GB VPS. |

The full build runs OCR on most GPUs: the OCR recognizers run on **libtorch**, which the server downloads by itself in the background (or `mokuro-bunko install-ocr` does) as a *backend pack* for the hardware it finds: CUDA for NVIDIA GPUs from Turing (GTX 16xx / RTX 20xx) on (x64 Linux and Windows, driver 580 or newer; older NVIDIA GPUs get the CPU pack), ROCm for AMD Radeon RX 6000/7000/9000 (Linux), or the CPU (all platforms).

## Quick start

Run `mokuro-bunko`. On a desktop it starts the app: a tray icon, and the first time Bunko's own window asks what this Bunko is for: add OCR to your Mokuro Reader library, host a library for readers, or be a processor for a library elsewhere (the browser shows the same pages where the window cannot open). Headless (a server, SSH) it runs what is set up, or the terminal setup when nothing is. `mokuro-bunko --help` lists the commands. On Windows, use `mokuro-bunko-cli` in a terminal.

The first browser visit to a new server (`http://localhost:8080`) opens its setup page, which first asks what this Bunko is for. **Add OCR to my Mokuro Reader library** is the short one: Bunko works on the library where Mokuro Reader keeps it (Google Drive, OneDrive, MEGA, a WebDAV server or a folder), readers keep reading from there, and on the server's own computer it needs no account (Bunko then listens on this computer only). **Host a library for readers** walks you through the admin account, who may join and remote access; `mokuro-bunko setup` does that in the console. On the setup page both end with OCR: pick a preset (Default is preselected; each says its licences and what it downloads), and the wizard installs the backend and the models then and there, part by part, and checks that the engines start, so a finished wizard reads new volumes without a visit to the admin panel. From a browser on another machine (Docker, a NAS) the setup page asks for the one-time **setup code** the server prints in its log at startup (`First run: create the admin account at http://…/setup (setup code: XXXXX-XXXXX)`).

### Linux

`install.sh` downloads the release for your CPU, checks the archive's sha256 and (with OpenSSL 3, or always with `--require-signature`) the manifest's signature, installs into `~/.local/lib/mokuro-bunko` (`/usr/local/lib/mokuro-bunko` as root), links `mokuro-bunko` into `~/.local/bin` (`/usr/local/bin` as root) and, for the full build, adds the tray to the applications menu. Options: `--version X.Y.Z`, `--systemd` (a systemd unit; a user unit, or a system unit when run as root), `--processor` (also writes the OCR processor unit, not started; full build), `--autostart` (the tray at login), `--prefix DIR`, `--dry-run`. The x64 build needs glibc 2.28 or newer (Debian 11+, Ubuntu 20.04+, RHEL/Alma 8+). Or unpack the archive yourself and run `./mokuro-bunko serve`, or `./mokuro-bunko tray` for the tray icon (x64 full build only; the arm64 lite build has no tray).

### Windows

Unzip the release anywhere and double-click **`mokuro-bunko.exe`**: a tray icon appears by the clock and the first time Bunko's own window opens its setup. In a terminal use `mokuro-bunko-cli`; `run.bat` runs the server in a console window instead, `doctor.bat` diagnoses problems. Config, library, logs and OCR models stay in a `data\` folder next to it (portable mode). `install.ps1` installs into `%LOCALAPPDATA%\mokuro-bunko\app` instead, with Start-menu shortcuts (`-Startup` for the tray at logon; parameters at the top of [`scripts/install.ps1`](scripts/install.ps1)), and keeps your data in `%LOCALAPPDATA%\mokuro-bunko`. For an NVIDIA GPU see [docs/setup-windows-nvidia-ocr.md](docs/setup-windows-nvidia-ocr.md).

### macOS

For Macs with Apple silicon only. Open the disk image and drag **Mokuro Bunko** to Applications. Opening it puts an icon in the menu bar and the first time opens its setup in Bunko's own window. The app is not notarized: if macOS says it cannot be opened, right-click it and choose Open once (macOS 15 and later: try once, then System Settings → Privacy & Security → Open Anyway); if it says the app is damaged, run `xattr -dr com.apple.quarantine "/Applications/Mokuro Bunko.app"`. The command line is `/Applications/Mokuro Bunko.app/Contents/MacOS/mokuro-bunko`. Intel Macs have no build: use the Docker image.

### Docker

Images are published at `ghcr.io/gnathonic/mokuro-bunko`:

| Tag | What | Replaces (0.5.2) |
|---|---|---|
| `latest` | Server + local OCR + optional nginx for fast downloads. linux/amd64. No OCR backend inside: once it serves, it detects the GPU the container was given (none, NVIDIA or AMD), follows `ocr.backend` and downloads the matching backend pack and the models of the enabled OCR engines into `/data`, in the background. | `deploy/Dockerfile` and `deploy/Dockerfile.unraid` (`unraid-cuda`) |
| `latest-cuda` | Another tag for the same image as `latest`. | new |
| `latest-lite` | Server only, distroless, a 12 MB download (43 MB on disk), amd64 + arm64 (the only image for arm64 hosts). OCR by remote processors. | new |

Each tag also has a versioned form (`0.7.0`, `0.7.0-cuda`, `0.7.0-lite`); pin one for production. The `latest*` tags follow stable releases; `beta` / `beta-lite` follow every release, pre-releases included.

**Run it** (everything in one volume; OCR on the CPU):

```bash
docker run -d --name mokuro-bunko -p 8080:8080 -v mokuro-data:/data \
  -e PUID=1000 -e PGID=1000 ghcr.io/gnathonic/mokuro-bunko:latest
docker logs mokuro-bunko      # First run: … /setup (setup code: XXXXX-XXXXX); the OCR download starts once setup is done
```

The server answers within seconds. **First admin**: open `http://<host>:8080/setup` and enter the one-time setup code from the log (needed even from a browser on the Docker host: the container does not see it as localhost).

**OCR backend**: downloaded in the background while the server already serves (on a first run, once the setup is finished): ~80 MB for the CPU, ~2 GB for NVIDIA (~350 MB from the release, the rest NVIDIA's CUDA libraries from PyPI), ~3 GB for AMD, then the models of the enabled engines. The log and the admin panel (OCR hardware and Processors) show the progress; local OCR starts by itself when it is done; a failed download is shown there with a Retry button (and retried by itself after 5, 15 and 60 minutes, unless the cause needs fixing first, such as disk space or the NVIDIA driver). Later starts reuse it, and so does an update while the backend is unchanged (a release loads only the packs it expects: 0.8.0 loads no 0.7.x pack and installs its own before OCR uses the backend); an update that changes it downloads the new pack in the background (~80 MB for the CPU, ~350 MB for NVIDIA as unchanged CUDA libraries are taken from the old pack, ~3 GB for AMD) and removes the old one; the models are kept. Starting the container with a different GPU (or setting `MOKURO_OCR_BACKEND` to a GPU it now sees) installs that GPU's backend the same way.

**NVIDIA GPU**: the host needs an NVIDIA driver **580 or newer** (CUDA 13), the [NVIDIA Container Toolkit](https://docs.nvidia.com/datacenter/cloud-native/container-toolkit/latest/install-guide.html) and a Turing (GTX 16xx / RTX 20xx) or newer GPU. Check with `docker run --rm --gpus all ghcr.io/gnathonic/mokuro-bunko:latest install-ocr --list` (it prints the driver and GPU it sees, and the pack it would install).

```bash
docker run -d --name mokuro-bunko --gpus all -p 8080:8080 \
  -v /srv/mokuro/data:/data ghcr.io/gnathonic/mokuro-bunko:latest
```

**AMD GPU** (Linux; Radeon RX 6000, 7000, 9000): pass the ROCm devices in. No ROCm on the host besides the kernel driver, and no special image.

```bash
docker run -d --name mokuro-bunko --device /dev/kfd --device /dev/dri -p 8080:8080 \
  -v /srv/mokuro/data:/data ghcr.io/gnathonic/mokuro-bunko:latest
```

The server keeps the groups that own those devices when it switches to `PUID:PGID`; with `docker run --user`, add them yourself (`--group-add`).

**Compose**: [`deploy/docker-compose.yml`](deploy/docker-compose.yml) (CPU, with commented NVIDIA and AMD lines), [`deploy/docker-compose.unraid-cuda.yml`](deploy/docker-compose.unraid-cuda.yml) (NVIDIA, `gpus: all`), [`deploy/docker-compose.lite.yml`](deploy/docker-compose.lite.yml), [`deploy/docker-compose.processor.yml`](deploy/docker-compose.processor.yml) (a GPU processor for a library elsewhere). Upgrading from an older `docker-compose.yml` or `docker-compose.lite.yml`? Keep your `MOKURO_REGISTRATION_MODE` line, or sign-up closes, even if `config.yaml` says `self`. Start: `docker compose -f deploy/docker-compose.yml up -d`.

**Unraid**: add the template [`deploy/unraid/mokuro-bunko.xml`](deploy/unraid/mokuro-bunko.xml) (`--runtime=nvidia` for an NVIDIA GPU with the Nvidia-Driver plugin, driver ≥ 580; for AMD replace it with `--device=/dev/kfd --device=/dev/dri`; PUID 99 / PGID 100, `/data` and `/config` under `/mnt/user/appdata/mokuro-bunko/`) or [`mokuro-bunko-lite.xml`](deploy/unraid/mokuro-bunko-lite.xml). The templates update themselves from `main` and default to the `latest` / `latest-lite` image; the first admin is created at `/setup` with the setup code from the container's log.

**Volumes and variables**:

| Path / variable | Purpose |
|---|---|
| `/data` | Library, database, logs, the OCR backend (`/data/backends`) and the OCR models (`/data/models`: 0.3–0.6 GB for hayai-nova depending on the device and precision, a few GB more with paddle-manga). Keep it on a persistent volume. |
| `/config` | Optional: with `MOKURO_CONFIG=/config/config.yaml` (as the Unraid template sets, like the 0.5.2 CUDA image) the config lives there; by default it is `/data/config.yaml`. |
| `PUID`, `PGID`, `UMASK`, `TAKE_OWNERSHIP` | The user the server runs as (1000:1000 by default; the Unraid template passes 99:100), file mode mask, recursive chown on start. |
| `MOKURO_NGINX_ACCEL=1` | Put the bundled nginx in front for library downloads (as in 0.5). |
| `MOKURO_OCR_BACKEND` | `auto` (default: the GPU the container sees), `cuda`, `rocm`, `cpu` (stay on the CPU even with a GPU), or `skip` (no OCR here; remote processors only, nothing downloaded). Decides which backend is downloaded. |
| `MOKURO_OCR_AUTO_INSTALL` | `true` (default): download the OCR backend in the background when it is missing. `false`: never by itself; the admin panel shows it missing, with an Install button (or `docker exec -u <PUID>:<PGID> mokuro-bunko mokuro-bunko install-ocr`, then restart the container: a running server does not notice it). |
| `MOKURO_*` | Most config keys (`MOKURO_<SECTION>_<KEY>`), see [docs/configuration.md](docs/configuration.md); not `cors.allowed_origins`, `ocr.upgrade.*`, `database.*` or `update.public_key` (config file only). |

The compiled models are unpacked once into the data volume (`/data/models`) and loaded from there. `docker exec mokuro-bunko mokuro-bunko doctor` checks the setup, including the OCR backend.

**Upgrading from the 0.5.2 images**: keep your volumes and variables and change the image to `:latest` (`deploy/Dockerfile` users and the Unraid `unraid-cuda` image alike; `:latest-cuda` is the same image). In the Unraid template, edit *Repository*. Then:

- The Python OCR environments in the data volume (`.ocr-env`, `.ocr-engines-env`, `.pip-cache`, `.tmp`) are no longer used and can be deleted; the volume now holds the OCR backend pack (`/data/backends`) and the models (`/data/models`).
- `OCR_AUTO_INSTALL` is no longer needed: the backend is installed on start by default. `true` keeps that on; `false` (the 0.5.2 template's default) is ignored, as in 0.5.2 it never stopped the install. To opt out, set `MOKURO_OCR_AUTO_INSTALL=false`. `MOKURO_BUNKO_OCR_ENV` / `_ENGINES_ENV` are ignored.
- `MOKURO_NGINX_ACCEL` defaults to off (as in the 0.5.2 `unraid-cuda` image; `deploy/Dockerfile` defaulted to `1`); set it to `1` to keep nginx in front (useful when nginx serves downloads).
- The health check is `mokuro-bunko healthcheck` (no curl or Python in the image).
- 0.5.2 processors cannot talk to a 0.7 library: update them too (see the [migration guide](docs/MIGRATING-0.7.md)).

Systemd units and reverse-proxy examples are in [`deploy/`](deploy/) and described in [docs/deployment.md](docs/deployment.md).

### From source

See [Building from source](#building-from-source).

**Something not working?** Run `mokuro-bunko doctor`: it checks your build, config, the OCR backend pack and models, free disk space and port, with fix hints. See [docs/troubleshooting.md](docs/troubleshooting.md).

## Desktop app

In the desktop app, a library server the app makes shows its setup and admin pages through the app (signed in by it) and opens no network port until it hosts readers: then it makes the admin account with a password and the admin page moves to the web. Otherwise a library server is set up and run from its own web pages, the same from another computer and in Docker: the first-run page `/setup` (OCR for a Mokuro Reader library, or a hosted library with its admin account, who may join and remote access; then an OCR preset and its install) and the admin panel.

**Settings → Setup wizard** lets an administrator review an existing setup. You can also choose **Run setup again** on Overview. Follow the setup screens with your current choices selected. Review changes before saving. On the library computer, the full build can also pair a processor with another server while your library keeps running. Scan interval and processing order are in Queue settings. Saving applies only changed settings. If you choose another library, Bunko opens the connection form for a separate confirmation. It keeps the original library in place.

**Overview** shows the current folder or cloud service, sync status and OCR activity. Use **OCR models** to choose readings, **Queue & scans** to schedule work or retry failed volumes, **OCR hardware** for installation and diagnostics, and **Processors** to check connected machines. **Status & updates** shows the installed version.

To convert a personal library for hosting, choose **Settings → Setup wizard → Host a shared library**. Bunko asks you to set an admin password if you need one. Once you start hosting, you can manage accounts, invitations and registration in Settings. **Connectivity** controls access from other devices.

Only an administrator can change the library mode. When you convert a personal library for hosting, Bunko moves your progress, history and settings into your admin account. If an incoming file differs from its copy in your admin folder, Bunko replaces that entire folder with the incoming files. Other users’ folders and the library’s books, OCR results and corrections stay in place.

On a desktop, `mokuro-bunko` starts the tray and opens setup on the first run.
Choose **Add OCR to my manga**, **Host a shared library** or **Help another computer with OCR**.
**Start Bunko at login** follows your current tray preference. You can change it
from the tray menu at any time.

For a personal library, **Open OCR queue** shows live progress and waiting volumes.
**Open settings** takes you to the library overview. After you start hosting,
the tray offers **Open admin panel** and **Open library**.
The queue link for personal libraries works independently of hosted queue visibility.

On Linux it is a StatusNotifierItem: it shows in panels that host StatusNotifierItem/AppIndicator icons (KDE Plasma, Xfce, LXQt, Cinnamon, MATE, Budgie; GNOME needs the AppIndicator extension), not in trays that only support legacy XEmbed (i3bar, stalonetray); it needs no GTK or AppIndicator library.

Windows 11 puts a new tray icon in the hidden-icons overflow (the **^** by the clock) at first: drag it onto the taskbar, or turn **Mokuro Bunko** on under Settings → Personalization → Taskbar → Other system tray icons. Every CLI command and flag has a home in the app: [docs/rust-port/GUI-COVERAGE.md](docs/rust-port/GUI-COVERAGE.md) maps each to its page, tray item or admin panel tab (or marks it CLI-only). The tray's OCR pause and **Start at login** have no CLI command (`mokuro-bunko processor service` starts a processor at login).

## Configuration

`mokuro-bunko setup` (or the first visit in a browser) creates an admin account and writes a config file. After that, edit `config.yaml` directly, use `mokuro-bunko config set <section.key> <value>`, or use the admin panel at `/_admin`.

Copy [`config.example.yaml`](config.example.yaml) for a documented starting point (it sets `storage.base_path` to `/var/lib/mokuro-bunko`, which usually needs root; change or remove that line to keep the per-user default). Key settings:

| Setting | Default | Description |
|---------|---------|-------------|
| `server.port` | `8080` | Listen port |
| `server.threads` | `0` | Async worker threads (`0` = `min(cores, 4)`) |
| `server.cache_mb` | `32` | Memory budget of the in-memory caches |
| `storage.base_path` | `~/.local/share/mokuro-bunko` | Library and database location |
| `storage.library.backend` | `local` | Where the library is: `local`, `folder`, `gdrive`, `onedrive`, `mega` or `webdav` (see [Cloud library](#cloud-library), [Local folder](#local-folder)) |
| `storage.library.path` | | `backend: folder`: the library folder, a full path (`/srv/manga`, `D:\Manga`) |
| `storage.library.folder_roots` | `[]` | The folders a browser on another computer may connect a library folder in (config file or `MOKURO_LIBRARY_FOLDER_ROOTS` only) |
| `registration.mode` | `self` | `disabled`, `self`, `invite`, or `approval` |
| `ocr.backend` | `auto` | `auto`, `cuda`, `rocm`, `cpu`, or `skip` (no OCR on this machine) |
| `ocr.generations` | one `hayai-nova` row | The OCR recipes every volume gets a layer from, in configured order (a preset runs its layers fastest first once each is measured) |
| `ocr.preset` | `default` | The saved recipe ID for Essential (`cpu-pair`), Comprehensive (`compare`), Everything (`handwriting`) or Custom (`custom`). Older IDs still load. |
| `ocr.local_processing` | `true` | `false` leaves all OCR to remote processors |
| `update.check` | `true` | Look for new releases in the background |
| `update.auto` | `true` | Install a newer release by itself at a quiet moment (self-managed installs only); `false` to update by hand |
| `catalog.enabled` | `false` | Web-based library browser |

Most keys can also be set from the environment (`MOKURO_<SECTION>_<KEY>`, e.g. `MOKURO_OCR_BACKEND`; not `cors.allowed_origins`, the `database.*` keys, `ocr.upgrade.*` or `update.public_key`, which only the config file sets), plus the shortcuts `MOKURO_HOST`, `MOKURO_PORT`, `MOKURO_STORAGE` and `MOKURO_CONFIG`. The full reference is [docs/configuration.md](docs/configuration.md).

## Cloud library

New in 0.8. The library can be the `mokuro-reader` folder of a cloud account instead of a folder on Bunko's disk: **Google Drive**, **OneDrive**, **MEGA** or any **WebDAV** server. Bunko finds the volumes Mokuro Reader put there, runs OCR, and writes the OCR files, covers and the reader's metadata back next to them. Mokuro Reader keeps connecting to the cloud storage as it does today, so Bunko needs no address on the internet and does not have to run while you read. It can still serve readers itself, from the cloud library as from a local one.

Choose the storage in the setup wizard or in the admin panel's Library overview, or from a terminal:

```
mokuro-bunko library connect gdrive|onedrive|mega|webdav
mokuro-bunko library status
mokuro-bunko library disconnect     # deletes nothing in the cloud
```

- **Google Drive and OneDrive** sign in through the browser. On a machine without one (Docker, a NAS, SSH) the sign-in is finished from any other device.
- **Google Drive**: Bunko signs in through Mokuro Reader's Google project and, like the reader, sees only the files made through it. The wizard asks which reader you use (release or beta).
- **MEGA** asks for the account's email and password; the password is not kept. **WebDAV** takes the folder's URL, a user and an app password.
- No password or token is written to `config.yaml`.

Every setting is in [docs/configuration.md](docs/configuration.md#library-location).

## Local folder

New in 0.8. The library can also be a folder you choose, on this computer, a second disk or a mounted share: pick the same folder as Mokuro Reader's **Local Folder** (Chrome or Edge on a desktop). Bunko treats it exactly like a cloud folder: it reads and writes it in place, writes the reader's queue file and its marker there, and puts its OCR files, covers and the reader's metadata next to the volumes. The reader keeps reading the folder directly. This is not **This computer**, which keeps the library in Bunko's own `library` folder.

```yaml
storage:
  library:
    backend: folder
    path: /srv/manga          # Windows: D:\Manga, or a share: \\files.example.com\manga
```

```
mokuro-bunko library connect folder --path /srv/manga [--create]
mokuro-bunko library disconnect     # leaves every file in the folder where it is
```

- The setup wizard and the admin panel's Library overview take the path. **Browse…** lists folders only in a browser on the server's own machine; anywhere else, type the path as the server sees it.
- From a browser on another computer, only a folder at or under `storage.library.folder_roots` (set in `config.yaml` or `MOKURO_LIBRARY_FOLDER_ROOTS`, none by default) can be chosen. System folders, Bunko's own folders and a folder holding them are refused for everyone ([Which folders](docs/configuration.md#which-folders)).
- Switching to another folder (or back to This computer) is a different library: the old folder stays as it is.
- What somebody else put there, and any whole folder, goes to a hidden `.mokuro-bunko-trash` folder inside the library when it is deleted through Bunko. The reader does not list it, and Bunko deletes it after 30 days. A single file that Bunko itself wrote, a volume uploaded through Bunko too, is deleted at once.
- In Docker, mount the folder and point Bunko at the mount (Bunko never changes the folder's owner, so set `PUID`/`PGID` to its owner):

  ```yaml
  volumes:
    - mokuro-data:/data
    - /srv/manga:/library
  environment:
    - PUID=1000   # the owner of /srv/manga
    - PGID=1000
    - MOKURO_LIBRARY_BACKEND=folder
    - MOKURO_LIBRARY_PATH=/library
    - MOKURO_LIBRARY_FOLDER_ROOTS=/library   # lets the wizard and Library overview choose it
  ```

  On Docker Desktop (Mac, Windows), changes made outside the container can take up to `storage.library.poll.idle_s` (5 minutes) to show.

## OCR

The recognizers hayai-nova and paddle-manga run on [libtorch](https://pytorch.org/) — the same torch 0.5.2 used, without Python — and so do nar-small, charspot-small and the AnimeText block detector on an NVIDIA or AMD card; everything else runs on [ONNX Runtime](https://onnxruntime.ai/) on the CPU. The default engine, the default detector and the first three engines below are Apache-2.0:

| Engine | What it is |
|---|---|
| `hayai-nova` (default) | [hayai-ocr v2.5 Nova](https://huggingface.co/JustANormalTinkerer/hayai-ocr-v2.5-nova): reads each text line, strong on display lettering and sound effects. |
| `paddle-manga` | [PaddleOCR-VL 1.6](https://huggingface.co/PaddlePaddle/PaddleOCR-VL-1.6) with a [manga LoRA](https://huggingface.co/sorryhyun/paddleocr-vl-1.6-manga-lora): a slower option for difficult text and handwriting, about 2 GB of model files (3.6 GB in fp32). It runs on the CPU too, but much more slowly: there prefer hayai-nova for everyday reading and add paddle-manga for difficult pages. |
| `ppocr-manga` | [PP-OCRv6 manga](https://huggingface.co/Kellenok/PP-OCRv6_manga) line detector and CTC recognizer on the CPU: small, reads scanned novel pages too. Its detector also feeds the other engines. |
| `charspot-small` | [manga-ocr-charspot-small](https://huggingface.co/muscgab/manga-ocr-charspot-small): finds and classifies every character of a text block, no decoder. Small and fast on the CPU; also reads on an NVIDIA or AMD card with the libtorch backend pack (the same text on both). Weights CC BY-NC-SA 4.0 (non-commercial). |
| `nar-small` | [manga-ocr-nar-small](https://huggingface.co/muscgab/manga-ocr-nar-small), its `r16` model: writes a text block in one pass, on the CPU or on an NVIDIA or AMD card with the libtorch backend pack (the same text on both). It works particularly well with `animetext-blocks`. Weights CC BY-NC-SA 4.0 (non-commercial). |

Besides the default `ppocr-manga` detector there are `ctd-lines`, the lines of [comic-text-detector](https://github.com/dmMaze/comic-text-detector), and `animetext-blocks`, [AnimeText YOLO12-x](https://huggingface.co/deepghs/AnimeText_yolo), which boxes whole text blocks for `charspot-small`, `nar-small` and `paddle-manga`. The five-model handwriting preset uses Paddle with AnimeText for a second look at difficult writing. The weights of both are GPL-3.0.

The models that are not Apache-2.0 are opt-in: nothing of them is downloaded until a generation uses one, and the admin panel shows the licence beside the name. They are in the release builds; a build made with `xtask dist --permissive-models` (without the `gpl-models` and `nc-models` features) neither offers nor downloads them. See [OCR engines](docs/configuration.md#ocr-engines).

The 0.5 `mokuro` engine and the `ctd`, `animetext` and `rtdetr` detectors of 0.5 are gone; see the [migration guide](docs/MIGRATING-0.7.md) for what happens to old configs and existing `.mokuro` files.

**The OCR backend** is installed once on a full build: the server (and a processor) does it by itself, in the background while it already serves, when local OCR needs it (a new server after its first-run setup), or run `mokuro-bunko install-ocr`. It looks at the hardware and installs the matching *backend pack* into `<storage>/backends/`:

| Pack | For | Download | On disk |
|---|---|---|---|
| `cu130` | NVIDIA GPUs, Turing or newer, driver ≥ 580 (Linux, Windows) | ~350 MB from the release + ~1.6 GB of NVIDIA CUDA libraries from NVIDIA's packages on PyPI | 3.2 GB (Windows: 2.5 GB) |
| `rocm7.1` | AMD Radeon RX 6000 (gfx1030; RX 6600/6700 too: `HSA_OVERRIDE_GFX_VERSION=10.3.0` is set automatically), RX 7000, RX 9000 (Linux) | ~3 GB | 6.8 GB |
| `cpu` | everything else (Linux x86_64, Windows, macOS on Apple silicon) | ~80 MB | 0.4 GB |

On the CPU, OCR runs in fp32 like 0.5.2 (bf16 is an opt-in on CPUs with AVX512-BF16). Every file is checked against the signed release manifest. `install-ocr` picks the pack `ocr.backend` asks for on this hardware (`auto`: the GPU it finds; `cpu`: the CPU even with a GPU; `cuda`/`rocm`: that GPU, or the CPU with a hint when there is none). `install-ocr --list` shows what it detected, `--variant` picks a pack by hand, `--from <dir>` installs from downloaded files (air-gapped hosts), and `ocr.install_from` / `MOKURO_OCR_INSTALL_FROM` makes every install do so. The Docker image carries no pack and installs it the same way. ROCm needs a few system libraries (`libnuma`, including the unversioned `libnuma.so`; Debian/Ubuntu: `libnuma-dev`, Arch: `numactl`) — `install-ocr` and `doctor` name what is missing.

**Models** (the compiled hayai-nova / paddle-manga packages for your GPU, and the PP-OCR files) are downloaded on first use into `<storage>/models/` and verified by sha256, so the first OCR run needs internet access and some disk (about 0.5 GB for hayai-nova, a few GB for paddle-manga). `install-ocr` fetches them up front; `mokuro-bunko models list|download|verify` manages them; `MOKURO_MODELS_DIR` points at a directory of files for air-gapped hosts.

The server scans the library in the background and OCRs every volume that is missing a sidecar. Results (`.mokuro` overlay files and `.webp` thumbnails) are placed alongside the source volumes. What runs is a list of **OCR generations** (`ocr.generations`, editable in the admin panel): each is a named recipe (engine, text detector, reading resolution, and how it uses the hardware) that writes its own layer, `<Volume>.mokuro` for the primary one and `<Volume>.<name>.mokuro` for the others. If one model gets a word wrong, switch readings in Mokuro Reader. The [OCR presets](docs/configuration.md#presets-ready-made-sets-of-layers) start with **Essential** (CharSpot and PP-OCR) on CPU and GPU. **Comprehensive** adds NAR-small and Hayai Nova. **Everything** adds Paddle with AnimeText for difficult handwriting. **Custom** keeps your current models for individual editing. Each row can be benchmarked and tuned on your own pages from the admin panel. Once every model of a preset has a measured speed, the models run fastest first, by the speeds the admin panel's presets section shows (a machine's benchmark when it has one, its recent processing speed otherwise; a machine that is offline still counts with its last known speed), so a faster additional layer can finish before a volume's main file; the order then stays until a model is about a tenth faster than the one just ahead of it, when all of them are sorted by speed again. Custom runs them in the order you list them. File names and the reader's layer order always follow your list. Existing OCR from older versions is kept and can optionally be replaced (`ocr.upgrade`, off by default).

Failures are visible: volumes that fail OCR appear on the Queue page (`/queue`) with a reason and retry count, and the server log is `<storage>/logs/server.log`. Failed volumes are retried with exponential backoff. How OCR scheduling works is described in [docs/ocr-internals.md](docs/ocr-internals.md).

### Remote processors

OCR can run on another machine, which is how a lite server on a 1 GB VPS gets its text. Create an account with the `processor` role on the library, then on the machine with the GPU install a **full** build (same version as the library) and run the setup:

```bash
mokuro-bunko admin add-user gpu-box --role processor   # on the library; asks for the password
mokuro-bunko processor setup                           # on the GPU machine: checks the account, writes processor.yaml, offers to run it as a service
```

That service starts the processor now and at every login (a systemd user unit on Linux, a launchd agent on macOS, a Startup entry on Windows); without it (declined, `--no-service`, or no systemd) setup prints the `mokuro-bunko processor serve --config processor.yaml` command to run yourself. The processor dials out to the library over HTTPS and one WebSocket, so nothing has to be opened on it and it works behind NAT. Behind a reverse proxy the `/_processor/` paths must pass WebSockets and unbuffered uploads: see the [deployment walkthrough](docs/deployment.md#remote-ocr-processors) and [remote OCR processors](docs/configuration.md#remote-ocr-processors). A Docker processor is in [`deploy/docker-compose.processor.yml`](deploy/docker-compose.processor.yml). Libraries and processors must both be 0.7 (protocol v3).

## Updates

The server checks `releases/latest` for a signed `release.json` every 12 hours (`update.check`, `update.channel`) and shows the result in the admin panel's **Updates** card. What the **Update and restart** button does depends on how it was installed:

| Install | Behaviour |
|---|---|
| Tarball, `install.sh` as a user, Windows zip or `install.ps1` | One click: downloads the archive, checks the ed25519 signature of the manifest and the sha256, swaps the executable and restarts. |
| `install.sh` as root (system unit), Docker, distro packages | Notice only: re-run `install.sh`, or pull the new image. |

From a terminal: `mokuro-bunko update check` and `mokuro-bunko update apply [--yes] [--restart]`. On a processor machine `update apply` replaces the binary, but `--restart` starts a library server, so restart the processor yourself (its service); Automatic updates are on by default: a self-managed install installs a newer release by itself when nothing is running, then restarts (Docker and package installs never do). Turn them off with `update.auto: false` (or the Updates card's box); a processor follows its library's version unless `processor.auto_update: false` is in processor.yaml. Turn the background check off with `update.check: false`.

## User roles

| Role | Browse | Download | Upload | Edit/Delete | Invite | Admin |
|------|--------|----------|--------|-------------|--------|-------|
| Anonymous | configurable | configurable | -- | -- | -- | -- |
| Registered | yes | yes | -- | -- | -- | -- |
| Uploader | yes | yes | yes, not into another account's series | own uploads and series | -- | -- |
| Editor | yes | yes | yes | all | -- | -- |
| Inviter | yes | yes | yes | all | yes | -- |
| Admin | yes | yes | yes | all | yes | yes |

Roles are a strict hierarchy: Admin > Inviter > Editor > Uploader > Registered > Anonymous. Each role inherits all capabilities of the roles below it.

A separate `processor` role is for [remote OCR machines](docs/configuration.md#remote-ocr-processors), not people: it can read the library and run OCR for it, nothing else. Only an admin can grant it.

## CLI reference

```
mokuro-bunko serve          # start the server (--host, --port, --ocr, --generations)
mokuro-bunko setup          # first-time setup wizard
mokuro-bunko doctor         # diagnose install/OCR problems (PASS/WARN/FAIL + hints)
mokuro-bunko admin          # users and invites: add-user, delete-user, list-users, change-role,
                            #   set-password, disable-user, approve-user, restore-user,
                            #   generate-invite, list-invites, delete-invite
mokuro-bunko config         # show, set, path, init, cors-add, cors-remove
mokuro-bunko library        # status, connect <gdrive|onedrive|mega|webdav|folder>, disconnect (a cloud or folder library)
mokuro-bunko ssl            # enable, disable, status, generate
mokuro-bunko tunnel         # status, cloudflare (a Cloudflare quick tunnel)
mokuro-bunko dyndns         # setup, status, update, enable, disable
mokuro-bunko update         # check, apply [--yes] [--restart]
mokuro-bunko models         # list, download [--engine E], verify   (full build)
mokuro-bunko processor      # serve, setup, status, service         (full build)
mokuro-bunko healthcheck    # probe /api/health, for container HEALTHCHECKs
mokuro-bunko install-ocr    # install the OCR backend pack for this GPU/CPU + the models (full build)
mokuro-bunko gui            # the desktop app's local pages: the first screen, a processor's pairing, settings and status
mokuro-bunko tray           # the tray icon (what `mokuro-bunko` with no arguments runs on a desktop; full build)
```

Global options: `-c, --config <PATH>` (or `MOKURO_CONFIG`), `-v, --verbose`, `--version` (prints the version, build flavor and target). `mokuro-bunko <command> --help` has the details.

## Building from source

Requires a recent stable [Rust toolchain](https://rustup.rs/). The frontends under `web/` are embedded at build time.

```bash
git clone https://github.com/Gnathonic/mokuro-bunko.git
cd mokuro-bunko
cargo build --release -p mokuro-bunko                           # full build
cargo build --release -p mokuro-bunko --no-default-features     # lite: server only
cargo run -p xtask -- torch-pack --variant cpu --out dist       # an OCR backend pack (cpu|cu130|rocm7.1)
mokuro-bunko install-ocr --from dist --variant cpu              # install it (same --variant)
```

Google Drive's built-in sign-in needs the Google client secrets, which are not in the repository: the release builds compile them in from `BUNKO_GOOGLE_RELEASE_DESKTOP_SECRET`, `BUNKO_GOOGLE_RELEASE_DEVICE_SECRET`, `BUNKO_GOOGLE_BETA_DESKTOP_SECRET` and `BUNKO_GOOGLE_BETA_DEVICE_SECRET`. A build without them works the same except that it signs in to Google Drive only with your own client (`storage.library.oauth.google`, see [docs/configuration.md](docs/configuration.md)).

Cargo features of `mokuro-bunko`: `ocr` (on by default: ONNX Runtime on the CPU, the libtorch pack loader, local OCR and the `processor` command) and `tray` (on by default: the desktop tray). The ONNX Runtime binaries are fetched at build time; libtorch only by `xtask torch-pack` (the binary never links it). The ONNX Runtime GPU execution providers `cuda`, `directml`, `coreml` remain as features but no release ships them (CI checks only `cuda`). Release archives, backend packs, the manifest and signatures are built with `cargo run -p xtask -- <command>`; Docker images with `docker build -f deploy/docker/Dockerfile[.lite] .` (see [docs/rust-port/PACKAGING.md](docs/rust-port/PACKAGING.md)); the design is in [docs/rust-port/ARCHITECTURE.md](docs/rust-port/ARCHITECTURE.md).

```bash
cargo test --workspace      # run tests
cargo clippy --workspace    # lints
```

## License

[Mozilla Public License 2.0](LICENSE). Every program archive carries a `THIRD-PARTY-LICENSES.md` listing the licences of all bundled dependencies and native components (generated at build time; a copyleft licence with no permissive alternative fails the build); the OCR backend packs carry theirs in a `licenses/` folder. No model is part of a program archive: models are downloaded when they are first used. The default OCR models are Apache-2.0; the opt-in ones are GPL-3.0 (`ctd-lines`, `animetext-blocks`) and CC BY-NC-SA 4.0 (`charspot-small`, `nar-small`), and the code that runs them is this project's own. Sources, attributions and the datasets the model cards name are listed in [docs/rust-port/MODELS.md](docs/rust-port/MODELS.md) §2.
