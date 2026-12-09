Mokuro Bunko @VERSION@ for Windows (@FLAVOR@)
==========================================

A self-hosted manga library server with OCR. One program, no Python, no
installer: unzip the folder anywhere and run it.

GETTING STARTED
---------------
1. Double-click mokuro-bunko.exe: an icon appears by the clock (Windows 11
   may put it under the ^ arrow), and the first time the setup opens in
   Bunko's own window (in your browser where that window cannot open).
2. Choose what this Bunko is for:
   - "Add OCR to my Mokuro Reader library": Bunko reads the volumes where
     Mokuro Reader keeps them (Google Drive, OneDrive, MEGA, a WebDAV server
     or a folder) and saves their text there. No account to make, and
     nothing is reachable from other computers.
   - "Host a library for readers": readers connect to this PC with their
     own accounts, so the setup has you make an admin account.
   - "Use this computer as a processor": this PC reads the OCR for a library
     on another machine; you pair it with that library.
   A library set up the first way can host readers later: Open admin panel
   in the tray menu, then "Let readers connect" on the Library tab.
3. The tray icon has the status, pause/resume, the admin panel, the library
   and "Start at login". Quit in its menu stops Bunko.
Or double-click run.bat for the server in a console window instead.

The "full" build runs OCR on this PC. Install the OCR backend once with the
setup wizard, or with
    mokuro-bunko-cli install-ocr
(in this folder): it uses an NVIDIA GPU through CUDA (driver 580 or newer,
about 2 GB to download) or the CPU, and goes into data\backends. OCR models
(a few hundred MB) are downloaded into data\models the first time a volume
is OCR'd.

ADDING MANGA
------------
Add volumes (.cbz) to your library as you do for Mokuro Reader. A library
Bunko keeps itself is in
    data\library\<Series Name>\<Volume>.cbz
New volumes are detected automatically and OCR'd in the background; the
admin panel shows the OCR queue.

Read your library with Mokuro Reader: https://reader.mokuro.app
(a hosted library: point it at the address the admin panel shows)

FOLDER LAYOUT
-------------
    mokuro-bunko.exe      the app (tray icon): status, settings; runs the server
    mokuro-bunko-cli.exe  the same program for a terminal: mokuro-bunko-cli --help
    mokuro-bunko-window.exe  Bunko's own window for its setup and admin pages
    run.bat               start the server in a console window
    doctor.bat            diagnose problems (run this if something doesn't work)
    PORTABLE.txt      keeps everything in data\ (see the file)
    data\             YOUR DATA: library, config.yaml, database, logs,
                      OCR models - back this up if you back up anything

UPDATES
-------
Updates install themselves by default, at a quiet moment (nothing running):
the new release is downloaded, its signature and checksum checked,
mokuro-bunko.exe and mokuro-bunko-cli.exe replaced, and the server restarts.
Your data\ folder is never touched. To update only when you click "Update and
restart" in the admin panel, untick "Install updates automatically" in its
Updates card (or set update.auto: false in the config).

MOVING / BACKUP / UNINSTALL
---------------------------
- Move or copy the whole folder anywhere (USB drive, another PC).
- Back up the data\ folder.
- Uninstall by deleting the folder.

TROUBLESHOOTING
---------------
- Run doctor.bat.
- Server log:          data\logs\server.log
- Tray log:            data\logs\mokuro-bunko-tray.<date>.log
- Volumes failing OCR are listed with their error in the admin panel's OCR
  queue.

Project: https://github.com/Gnathonic/mokuro-bunko
Licence: MPL-2.0 (LICENSE.txt). Third-party components and their licences:
THIRD-PARTY-LICENSES.md.
