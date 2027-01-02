# Changelog

## [Unreleased]

### Fixed
- **Bunko uploads files to a WebDAV server under temporary names.** The
  server renames each file once the upload is complete. A volume you replace
  stays available until then. If the server cannot rename a file, Bunko
  uploads it under its final name and says so in the log.
  Bunko removes leftover temporary files at the next start or after a day.
- **Bunko lists WebDAV libraries folder by folder** on servers that return
  only one level at a time, including those built on SabreDAV.
- **When the server's disk is full, Bunko shows a page explaining how to make room.**
  You can still read volumes in Mokuro Reader and usually delete them. Bunko refuses
  uploads and new sign-ins and waits to start new OCR jobs. Normal service resumes
  automatically when there's enough space. Bunko can usually start on a full disk if
  it can open the database. If there's too little space to start, Bunko's log says the
  disk is full and names the affected folder.

## [0.8.0-beta.5] - 2027-01-01

Bunko can finish deleting a volume on a second try. Large uploads to Google
Drive can resume after a break in the connection. When the server's disk
fills up, you stay signed in and an admin can still delete volumes to make room.
You can update straight to beta.5 from beta.1, beta.2 or beta.3. An update from
beta.4 keeps the installed OCR pack and downloads no new one. Beta.4 can still
open the database.

### Fixed
- **Bunko checks the library before it says a volume is deleted.** It looks for
  the book, its OCR text, its cover and the correction files beside it. A second
  delete can remove what the first one left.
- **A delete returns an error when Bunko cannot reach the storage.** It can be
  tried again once the storage is back.
- **On Windows, if another program locks one of a volume's files against
  deletion,** Bunko reports an error and leaves the whole volume in place.
- **An uploader can delete their own volume in somebody else's series** without
  a permission error for its text and cover.
- **A large upload to Google Drive can resume after a connection breaks.**
  Bunko asks how much arrived and sends the rest.
- **You can delete a volume you uploaded to OneDrive through Bunko.** Bunko
  requests permanent deletion for files it wrote. If OneDrive does not support
  permanent deletion, the files go to the recycle bin.
- **A full disk no longer signs you out.** Your session stays valid even if
  Bunko cannot record its last use. If there is no room for a new sign-in,
  Bunko says the server's disk is full or cannot be written (507, was 500).
- **Bunko tells you when the server does not confirm a sign-out.** You are
  signed out in this tab. If the disk is full, the session can stay valid on
  the server until it expires.
- **Two uploads can start a series at the same time** when both are from the
  same account or the series has no owner.
- **When a connected folder or WebDAV library is offline or looks empty,**
  Bunko keeps everyone's corrections and remembers who owns each series and
  who uploaded each volume.
- **When Bunko recognises a rename on Google Drive, OneDrive or MEGA,** a
  volume keeps its uploader and corrections, and a series keeps its owner.
- **Bunko resumes saving OCR text and covers at the first restart** after an
  interrupted upload, move or delete in the cloud, on a WebDAV server or in a
  folder you chose. A second restart was sometimes needed for files Bunko
  makes itself. Your own uploads were unaffected.
- **Deleting a link in the library leaves its target alone.** The same goes
  for replacing a link to a file. Both work when the file is gone. Bunko
  refuses to delete links that lead outside the library.
- **Extra slashes and single dots between slashes in a library address** no
  longer change which file it leads to.
- **WebDAV answers 507 instead of 500** when a request such as making a folder
  fails because the account running Bunko has used up its disk quota. Uploads
  already answered 507.
- **SQLite 3.51.3 fixes the WAL-reset bug.** In rare cases two connections
  writing to the same database at the same instant could damage the file.
  Nothing to do after the update.
- **On Linux, Bunko can keep running when SQLite cannot read or write a page
  of its WAL index.** As on Windows, the error can be confined to one request.
  Bunko builds SQLite from its own copy with one patch (`third_party/README.md`).

## [0.8.0-beta.4] - 2026-12-27

OCR no longer uses more and more memory while it works through a long queue, on a
library server or on a processor. Setup now starts with sign-up closed. A library in
the cloud, on a WebDAV server or in a folder you chose shows files under nearly any name,
and Bunko is more careful when it merges, moves and deletes there. The rest is mostly a
batch of fixes from a search for everything that could grow without a limit: connections
that go silent, open sign-up, pages left open, log files, and memory on graphics cards.

**A library in the cloud, on a WebDAV server or in a folder you chose is listed again once
at the first start.** Bunko answers with what it knows meanwhile. Files whose names it
left out until now appear in the library, and OCR reads the new volumes as usual. Some
names have a mark: `Ranma 1/2` on Google Drive or MEGA is shown as `Ranma 1␛／2`. The
storage keeps its own names.

**A machine that reads with an OCR backend pack downloads a new pack once.** The old pack
stays until the new one is in place, so there must be room for both and for the download:
on Linux about 6 GB free with an NVIDIA card, 12 GB with an AMD card.
- An automatic update, or the Update button, brings the pack along. If there is too
  little room, the machine stays on the release it has.
- After you replace the program by hand or take a new container image, Bunko downloads
  the pack at the next start. The machine does no OCR meanwhile. If there is too little
  room, a library server does no OCR at all until you free some and press Retry; a
  processor goes on with the engines that need no pack.
- With `MOKURO_OCR_AUTO_INSTALL=false`, only the engines that need no pack go on reading
  then (ppocr-manga, nar-small and charspot-small) until you install it: press Install in
  the admin panel (on a processor, in its dashboard), or run `mokuro-bunko install-ocr`
  (`--processor` on a processor) and restart Bunko. If the program updated itself and the
  card is read through Vulkan, run that command and restart too: nothing asks for the
  Vulkan pack.
- If `MOKURO_TORCH_PACK` names a pack, unset it before you update: this release does not
  open an older pack. If you install from a folder (`ocr.install_from`), put this
  release's pack archive there first.
- Going back to beta.3 by hand downloads beta.3's pack again. If the library is on the
  server's disk, first copy OCR files that other programs made: at its start, beta.3
  deletes those it cannot read (in UTF-16, with a byte order mark, or without read
  permission).

**Known limits** of a library in the cloud, on a WebDAV server or in a folder you chose:
- When the storage has been full for several minutes, deletes and renames through Bunko can
  be refused until there is room again. Make room in the storage itself, for example on its
  website or in its own app.
- In a library in a folder you chose, Bunko goes on trying every few seconds to write the
  `series.json` and the OCR queue file of a series folder it may not write to. The storage
  status names each file once. Give Bunko write access, or move that folder out of the
  library.
- Do not use a WebDAV library in which one folder appears under two spellings through a
  link: Bunko takes the two for copies, and a merge can delete the only one.
- On WebDAV, a file that arrives between the storage's last answer and the delete of its
  folder goes with the folder. Deleting a folder with hundreds of subfolders takes longer
  than before, and other writes wait for part of it.
- After a large removal, what Bunko itself wrote within the last hour can stay listed until
  the whole library is listed again.
- A file whose name already has the sign `␛` in it counts as a new file.
- In a library folder on Windows, names that end in a dot or a space, and device names like
  `CON`, are not listed.

### Added
- `ocr.worker_memory_mb` (`MOKURO_OCR_WORKER_MEMORY_MB`) and, in `processor.yaml`,
  `processor.worker_memory_mb`: how much memory the OCR worker may hold before a fresh one
  takes over. Unset, it is half of the machine's memory, but at least 3 GB and at most
  12 GB (on Windows, where a card's memory counts too, at least 10 GB and at most 16 GB).
  `0` turns the limit off.
  A processor that goes back to beta.3 needs `processor.worker_memory_mb` taken out of
  `processor.yaml` again if it was set: beta.3 does not start with a setting it does not know.

### Changed
- **Setup now starts with sign-up closed.** The first-run setup page and
  `mokuro-bunko setup` suggest that only admins create accounts, instead of anyone; you
  can still choose otherwise. `deploy/docker-compose.yml` and
  `deploy/docker-compose.lite.yml` leave sign-up closed too. Servers already set up keep
  their setting. **If you use one of these two files, keep your
  `MOKURO_REGISTRATION_MODE` line when you take over the new one,** or sign-up closes,
  even if `config.yaml` says `self`.
- **Bunko lists files and folders of a cloud library or a library folder under nearly any
  name.** `Re:Zero 1.cbz` is shown as it is. What cannot be in a path on every system is
  shown with a mark: `Ranma 1/2` on Google Drive or MEGA is `Ranma 1␛／2`, and a `\`, a `:`
  after a single first letter, a control character or a byte that is not UTF-8 has a mark
  of its own. [The table](docs/configuration.md#names-bunko-shows-another-way) is in the
  documentation, with the few names Bunko still leaves out. The storage keeps its names,
  and what Bunko writes beside such a file gets the real name. Nextcloud can take a name
  that is not UTF-8 for another file's: Bunko lists such a file and refuses to rename or
  delete it, so the other one stays as it is.
- **A new file or folder whose name the library storage does not take is refused at once**
  (400), before the upload is read, and Bunko keeps nothing of it. Files the storage
  already has under such a name can be used as before.
  - OneDrive takes no `" * : < > ? \ |` in a name, and a library folder on Windows has the
    rules of Windows. A WebDAV server is asked which characters it keeps.
  - A name that Bunko would show another way (`X: 1`, or one with a `\` in it) is refused
    in the same way, and so is a name of more than 255 bytes on a WebDAV server, unless
    the server keeps such names.
  - With Bunko on Windows, a path with a backslash in it is refused in every library, also
    in the `Destination` of a `MOVE` or `COPY`: folders are separated by `/`.
- **The admin panel names the OCR files that Bunko cannot use and that keep a volume from
  getting its text,** with the reason, under Overview; the log does too. Bunko looks at
  start and every five minutes. What it then does in a library on the server's disk:
  - A file it cannot read, for example for want of permission, is renamed to
    `<name>.unreadable` after 10 to 15 minutes, when the volume's archive can be read, and OCR
    makes the text again. The renamed file keeps any corrections. Bunko never deletes it
    or puts it back, and says when it can be read again.
  - While no OCR can run (this server runs none, and no processor is connected), no file is
    renamed or deleted: nothing would make the text again. The page says so, and Bunko goes
    on once OCR can run.
  - A damaged file, or one with characters that are not UTF-8, stays as long as Bunko can
    tell that it names pages the volume's archive does not have, also when Bunko wrote it:
    OCR could not make the text of those pages again. The page says how many it knows of.
    Replace the archive with a complete one, and Bunko goes on.
  - A damaged file that may hold corrections is renamed in the same way: any that Bunko
    did not write, or that was changed since. This happens at start, or at the first look
    at which OCR can run, if the file has not changed for ten minutes, else once it has
    stayed the same for 10 to 15 minutes. One that does not hold up OCR (a correction, a file
    made by hand, that of a model that is switched off) stays where it is, and the page
    names it until it is repaired or gone. When the same file is put back again and again,
    Bunko keeps one renamed copy.
  - A damaged file that Bunko wrote itself, and that nobody changed since, is deleted, but
    not while the volume's archive is there and cannot be read. When it held up OCR, OCR
    makes the text again. The log names each. One byte order mark at the start of a file is
    no damage.
  - A file that holds up OCR and has characters that are not UTF-8, a few damaged ones or
    all of them (Shift_JIS, for example), is renamed as well. The new text gets the id
    that Mokuro Reader knew the volume by, so nobody loses their place in it.
  - A file whose text is whole stays: one with the wrong name (compressed without `.gz`,
    or `.gz` and not compressed), compressed more than once, saved as UTF-16, or with
    other data behind the text.
  - When more than five files that block OCR cannot be read, none is renamed. No damaged
    file is deleted or renamed while more than five OCR files of any kind cannot be read.
    A folder that cannot be listed counts as one. Nor is a file that cannot be read
    renamed while five such renamed ones are in the library.

  In a connected folder or a cloud library Bunko renames and deletes nothing. There it
  checks the main file (`<volume>.mokuro`) of each volume that is directly in a series'
  folder, and names folders that have an OCR file's name.
  [Troubleshooting](docs/troubleshooting.md#bunko-says-that-a-file-blocks-ocr-or-that-it-renamed-one)
  says what to do about them and how to put one back.
- **Which names are one name is decided by one rule everywhere, shared with Mokuro Reader.**
  Capitals, accents written in either Unicode form, `ß` and `ss`, `ı` and `i`, and
  characters that show nothing (a zero width space) no longer make two names, wherever
  Bunko compares names: files and series folders, owners, OCR, covers, the catalog, a cloud
  library's index and `doctor`. Which names of plain English letters are the same does not
  change, and no file is downloaded again for this.
  - Which files belong to a volume is decided by the same rule. `STRASSE.mokuro` beside
    `Straße.cbz` is its OCR file, `V.WEBP` the cover of `V.cbz`, and an OCR layer's id may
    be in capitals (`V.GCV.mokuro` is layer `gcv`). The catalog lists such layers too.
    Bunko writes to the spelling already there and renames or moves no file, with one
    exception: a `V.EDIT.mokuro` in a library on the server's disk goes to the account
    that last wrote it, as a `V.edit.mokuro` does. For such a library
    `mokuro-bunko doctor` lists the files concerned.
  - Two series folders that this rule makes one (`Straße/` and `STRASSE/`) have one owner,
    the one recorded last. If their names also differ in spaces and each has its own
    owner, the series is shared: nobody owns it, and each account keeps control of its
    own volumes. `doctor` names the records that went.
  - An account's own correction is always listed as `<volume>.edit.mokuro`, the name every
    Mokuro Reader shows. Shared corrections (`V.curated.mokuro`) are one file for
    everyone: if the folder has it under a name that Mokuro Reader up to 1.12 does not
    show (`V.Curated.mokuro`), a save under the usual name is refused (409,
    `case-variant`), and the answer says which rename helps and who can do it.
  - The `ambiguous-name` refusals are gone. One kind of new name is still refused (409,
    `unsupported-name`): one whose `.cbz`, `.mokuro`, `.mokuro.gz`, `.webp` or `.nocover`
    ending is spelled with a character that shows nothing or only looks like the letter.
    Mokuro Reader would not see such a file. One that is there already keeps working.
  - Mokuro Reader up to 1.12 compares names more strictly, so it does not show a few of
    these files as part of their volume; `doctor` says which, with a rename that helps.
    `/login/api/me` and the marker file of a cloud library say which rule the server
    follows (`sidecar_rule: 2`).

  More in [the migration page](docs/MIGRATING-0.7.md).
- **A merge of two spellings of a series, or of duplicate folders, in a cloud library looks
  before each step.** Before it removes a copy it checks that the other copy is there, and
  before it moves a file, the folder the file goes into. If a check does not show what the
  merge was planned for, the file stays where it is and the merge is planned again. So a
  file that somebody renamed or moved meanwhile stays where it was put.
  - A volume Bunko's index does not show yet waits, and the rest of the series is merged.
  - Different `.DS_Store`, `Thumbs.db` or `desktop.ini` files in both folders do not stop
    the merge. The one of the folder that stays is kept.
  - One OCR queue file (`.mokuro-series-queue.json`) stays, the one readers go by, and the
    other goes to the trash. Two of them do not hold the merge back, nor does one that the
    storage does not let Bunko read, and the storage status does not ask which one to keep.
  - If Bunko stops while it replaces a file on MEGA, the next start leaves one file of that
    name, the new one. The replaced one goes to the trash.
- **A file or folder with a tag from MEGA's apps is read like any other.** When Bunko
  renames it, its tags, label and description stay.
- **"Keep this copy" and "Keep that copy" say what they remove.** The question names the
  files that go, to the provider's trash where it has one. When the
  copy you keep has no archive, the other archive stays. A folder with something in it is
  not removed for a file of the same name; the message says what to do instead. Between
  two folders, the question says that the other one goes with everything in it.
- **A folder of a cloud library or a library folder is removed as empty only when the
  storage says that nothing is in it.** A file the storage reports an error for, a link or a
  file on MEGA that does not decrypt counts.
  - After a merge, an emptied folder with something like this in it stays, under the name
    `fate (not merged)`, and the series takes uploads and OCR. If the storage does not
    rename it, or does not say what is in it, the storage status says so.
  - A client that deletes such a folder gets a 409, and nothing is removed. On a WebDAV
    server the same goes for a series with such a file in it, or with one Bunko did not
    show yet. "Keep this copy" between two folders on a WebDAV server keeps to this too.
  - Bunko can only go by what the storage answers.
    [What to do with such a folder](docs/configuration.md#folders-that-hold-something-bunko-cannot-list)
    is in the documentation.
- **When the library storage refuses an upload, a move or a delete for good, Bunko keeps
  nothing of it.** The request fails, and no copy stays in the outbox and no entry among
  the storage's conflicts.
  - A volume whose OCR result is refused, for its name or its size, or because something
    Bunko cannot list has the name already, fails with that reason and is read again only
    after growing pauses. Bunko keeps no copy of the result.
  - The storage status still names what Bunko writes by itself and the storage refused
    during the upload, each file once, however often it is made again. The entry goes once
    the storage takes the file. If the storage does not take the name at all, the failed
    volume says so; for a cover, only the log does.
- **When the library storage fails a request, the answer says what kind of failure it is,**
  such as "the library storage is unavailable". A signed-in admin also reads the storage's
  own message (the operating system's, for a library on the server's disk), and the
  server's log has it whoever asked. Statuses and `Retry-After` stay.
- **The library's marker file (`.mokuro-bunko.json`) is not served over HTTP or WebDAV.**
  A request that reads it, and a COPY or MOVE from it, is answered as for a file that is
  not there, in any folder and any spelling of the name, and no listing shows it. The same
  holds for a copy that a file-sync program leaves beside it. Bunko keeps the file in the
  library folder and reads it there.
- **Bunko speaks HTTP/1.1 only.** A proxy that speaks HTTP/2 without TLS (h2c) to Bunko
  must be set to HTTP/1.1.
- **WebDAV locks have limits.** A lock ends after a week at most, and one account can no
  longer take all of them. Mokuro Reader uses none.
- **The compose file for a processor keeps the backend and models on its volume.** They
  were inside the container unless `processor.storage` was set, so each new image
  downloaded them again. A container you already have does not change;
  [the Docker section](docs/deployment.md#docker) says how to move its storage.
- **The compose files show how to limit a container's log,** commented out.
- **The Mac download says that it is for Apple silicon only,** in the release page's table
  and in its file name (`mokuro-bunko-<version>-macos-arm64.dmg`), and `install.sh` says so
  on an Intel Mac, where the Docker image works.
- **On the queue page, a volume that only held or paused machines could read** gives
  "Waiting for a machine that takes no new work now" as the reason it waits.
- **The catalog's OCR status (`/catalog/api/ocr-status`) answers with what the page shows,
  and only that:** the volume being read, its progress and the time left.
- **The log names an archive that cannot be read when its cover is to be made.** Bunko
  tries again later, at the latest after a restart.

### Fixed
- **OCR no longer uses more and more memory while it works through a long queue.** The
  process that reads the volumes gives its memory back when it exits, a minute after its
  last volume. On a queue that never paused, it never exited. It is now replaced by a
  fresh one between two volumes once it holds more than its limit, and in any case after
  250 OCR sessions and an hour. It takes no new work, finishes the volumes it is reading and
  exits; what it had not started goes back to the queue, and the queue goes on by itself
  in the new process. A benchmark is never cut short: the replacement waits for it. The log
  says why each time, and the list of processors shows "Replacing OCR worker" meanwhile.
- **A processor (`processor serve`) gives its memory back too.** It read the volumes in
  its own process, so it grew until it was restarted, and on a busy one the system could
  end it for lack of memory. It now reads them in the same kind of separate process as a
  library server (`mokuro-bunko ocr-worker`), which is replaced in the same way and exits
  a minute after the last volume. It stays connected throughout. (A library older than
  this processor shows it as paused by its owner while the process is replaced.)
  - If that process crashes, the processor stays up, connects again and goes on. The
    library gets the volumes back and counts nothing against them, as before.
  - After a quiet minute the next volume waits for the models to load again.
  - The copy of an archive that a processor keeps for a volume's next job (the order "by
    volume") goes with that process: after it was replaced, or left after a quiet minute,
    the archive is downloaded again.
  - If the process cannot start at all, the processor stays connected and says so: in its
    log, in `processor status` and in the library's list of processors. It takes no work
    and tries again after longer and longer waits, also when the connection to the library
    drops meanwhile.
  - The process is not given the processor's password in its environment.
  - An automatic update of a processor now waits for that process to exit before it
    switches, as on a library server.
- **The OCR worker and `processor serve` no longer grow with every volume they read.**
  Each time an engine was loaded, and on graphics cards with every page as well, some
  memory stayed behind for as long as the process ran, until a machine that read without
  a pause ran short of it. The causes were in the libraries the OCR backend uses:
  - every libtorch engine left a small object behind for each of its weights, on every
    system;
  - on AMD cards, the ROCm runtime kept a record of each copy to the card, and a
    profiler that comes with libtorch kept one of each model loaded;
  - on NVIDIA cards, each session left the convolutions it had prepared behind;
  - on Windows, with a graphics card or without, each session left threads running, and
    their number only ever rose.

  The fixes for the object left for each weight and for AMD's record of each copy are in
  this release's OCR backend pack, which an update downloads once. The others are in the
  program.
- **On the Vulkan route, a model that is no longer in use gives its graphics memory back.**
  With two OCR sessions at a time (`ocr.concurrency` or `processor.max_sessions` of 2 or
  more), each volume read with one model while another stayed loaded left a copy of that
  model's weights on the card, until the card was full. With one session at a time, part of
  the memory stayed in use until the program ended. The fix is in this release's Vulkan
  pack, which an update downloads once.
- **A Vulkan card that is short of free memory for a moment is tried again later.** Until
  now, a model that did not fit because another program held part of the card's memory was
  never tried on that card again.
- **Nobody can sign up before setup is finished.** Until the server has an admin account,
  sign-up is refused. After that it works the way you chose in setup. The first admin made
  with `mokuro-bunko admin add-user` also finishes setup, and nobody asks you who may join:
  anyone can sign up then, unless `registration.mode` says otherwise. Set it first,
  restart, then add the admin.
- **Setup reports an error when it cannot save your answers** about sign-up, readers, the
  listen address, HTTPS or Dynamic DNS, and stays open. Make the config file and its
  folder writable, then finish setup again.
- **Open sign-up is limited.** Accounts opened without an invite are limited per client
  address and for the whole server. Behind a proxy on another host or in another
  container, set `server.trusted_proxies`, or everyone counts as one address. In
  `approval` mode sign-up stops while 100 accounts
  wait for you, the ones already waiting included; the server log says so. Approve or
  delete some, or set `registration.mode: invite` meanwhile. No account is ever removed
  by this.
- **A stalled connection no longer holds up updates for ever.** An update check or a
  download of the program that gets no more data fails and is tried again later. The
  server stops without waiting for an update check; it still waits for an automatic
  update that is being installed.
- **An automatic update of a processor is no longer lost when the connection to the
  library drops while it installs.** The processor waits for the install to end and then
  restarts once into the new version.
- **An automatic update that failed and could not be undone is no longer reported as
  successful,** and the clean-up that follows a successful update does not run then.
- **Bunko can start while the WebDAV server or MEGA cannot be reached.** The library is
  shown as Bunko last saw it, the storage status says that the storage cannot be reached
  and gives the last error, and Bunko keeps trying. Once the storage answers, the library
  is current again without a restart.
  - The start waits up to 10 seconds for the storage before the web pages open. When Bunko
    connects, a server that takes a request and does not answer it for 30 seconds counts as
    one that cannot be reached, and one that is too busy to write is asked again what it
    can do.
  - A password the WebDAV server refuses is still named as the problem and is not tried
    again: connect the library again with the right one. The same goes for a MEGA session
    that has ended.
- **On a WebDAV or OneDrive library, one folder that refuses writes holds up its own files,
  not the whole library.** What Bunko made for that folder waits on this machine, and
  `catalog.json`, the list of all series, waits with it. Bunko tries the files again, and
  after three refusals the storage status says so. The same holds for a WebDAV server that
  answers 405 when its disk is full. Bunko asks you to sign in again only when the library
  folder itself refuses (on OneDrive, the drive's root). If your account can write nowhere
  in the library, new OCR work waits and the storage status says why.
  [Known limits](docs/configuration.md#folders-bunko-may-not-write-to).
- **Apache, nginx with its `dav-ext` module, SFTPGo and rclone can be used as WebDAV
  servers:**
  - On a server that wants a folder's final slash (Apache, nginx), Bunko connects, and
    series are moved, renamed, merged and deleted. Bunko's own test folders do not stay
    behind; a `.bunko-probe-d` that an earlier version left in the library folder goes at
    the next start.
  - On a server that marks a file's version as weak for its first second (Apache), Bunko
    goes on knowing the files it wrote. It does not write a series' OCR queue file again
    and again, and removes its copy of what it sent soon after.
  - A volume whose name is nearly as long as a disk allows can be saved, with its OCR and
    its cover. Neither it nor a file whose own name gets too long holds up `catalog.json`
    for the whole library.
  - A file in the place of a folder does not keep Bunko from showing what changes on the
    server.
- **A delete, a move or a rename in a cloud library or a library folder touches only what it
  was asked for.**
  - On a WebDAV server or in a library folder, a folder that has taken a file's place by
    then, or a file a folder's, stays as it is: Bunko answers 412 or 409 and lists what is
    there. A volume whose archive stays keeps its OCR text and its cover.
  - What is moved onto another file or folder, or a file copied onto one, replaces it only
    while the storage still has the original. Otherwise the answer is 412, and nothing is
    removed. A move on a WebDAV server to a name that a folder has taken by then gets the
    same answer.
  - When a WebDAV server refuses a delete (409), or moves or deletes only a part of a folder
    (207), the request fails, and Bunko shows what is where.
- **A cloud library or a library folder lists what is there:**
  - A file or folder that Bunko wrote to a WebDAV server or into a library folder is no
    longer listed once somebody else removed it there, however soon that was, and also when
    Bunko was not running. Neither is a file that Bunko wrote to any cloud library and then
    removed. Entries left from before go at the next start; what is still in the storage
    stays listed.
  - On a WebDAV server or in a library folder, a folder made or put where a deleted one was
    shows its own files only. Files put back there from a backup are listed, also when they
    look to the storage as they did before. So is what Bunko renamed and somebody else put
    back under its old name.
- **A library folder that is suddenly empty counts as away,** as one whose disk or share is
  not mounted: the library is offline, and nothing is removed or written until its files
  are back. If you emptied the folder on purpose, put any file into it, or disconnect the
  library.
- **Deleting, moving or renaming a volume or a series no longer fails because Bunko is
  writing beside it at that moment,** such as a cover or an OCR result. A `DELETE`, `MOVE`,
  `COPY` or `MKCOL` waits up to five seconds for a write to the same file or folder and is
  then answered by what is there. When that write takes longer, or a volume or another file
  was uploaded or replaced meanwhile that the request would remove, the answer is 423 as
  before and nothing is changed. The text and cover of a volume, and its corrections when
  the volume goes, are deleted also when they are newer. A `COPY` of a folder keeps other
  writes out of its destination until it is done.
- **A folder is not copied or moved onto a folder it is in** (403).
- **What Bunko made for something you deleted is not kept.** When a volume is deleted while
  its OCR result is being saved, the result goes, also when another volume has the name by
  then. An OCR result or a cover that still waited for a deleted folder is not sent into a
  new one of that name; the storage status names it. A new file of Bunko's that the storage
  refused, for want of space or for another reason, or whose upload broke off, is dropped
  when you delete it.
- **While the library storage is full, the files Bunko has waiting send nothing between two
  tries,** which are 5 to 60 minutes apart. Each try is made with another of them, so one
  that is too large for the space left does not hold back the rest. Only the small file that
  says which Bunko manages the library is still tried as usual.
- **While Bunko holds back the removal of many files that went from a cloud library or a
  library folder at once, what it has to write into their folders waits.** It is not made
  again every few seconds, and the rest of the library is written meanwhile, also after a
  restart. Once the folders are back, those files are written. What Bunko itself wrote
  within the last hour can stay listed until Bunko lists the whole library again.
- **While it holds them back, the admin panel says what happens next.** Bunko lists the
  folder again every 10 minutes and takes the files out of the library once two lists in a
  row miss the same ones, unless they are put back before that. When the library's own
  folder was removed, renamed or moved, Bunko removes nothing until it is back in its
  place.
- **An upload to a cloud library is not given up because Bunko closes the library at that
  moment.** It is sent at the next start. On MEGA, the old version of a file replaced at that
  moment is removed at the next start.
- **On a cloud library, a file Bunko has just written can be renamed at once,** and a cover
  Bunko made stays with its volume when the volume is moved over another one.
- **A cloud file whose name is stored in decomposed Unicode (macOS writes names this way)
  is replaced in place.** An upload over it leaves one file of that name.
- **Renaming a volume with `#` or `?` in its name**, such as `Vol #2`, **takes your
  corrections along.** A `MOVE` or `COPY` onto `series.json`, a queue file or the marker
  file is refused in every series, whatever characters its name has.
- **A series' queue file no longer misses a volume that finished while the library was
  being looked through.** Mokuro Reader could miss that such a volume's OCR was ready.
- **When an OCR file can be read again, its text appears,** also when the file's size and
  date are the same.
- **In a library on the server's disk, a series folder the server may not write no longer
  makes it walk the whole library every few seconds for good.** Bunko now waits longer after
  each failed try, up to the regular rescan, and logs each kind of failure once with the
  reason, then again every 6 hours while it lasts. A library root it cannot read is still
  tried every few seconds, and logged the same way. Repairs Bunko cannot see, such as fixed
  permissions, freed disk space or a file another program let go of, can take up to 6 hours
  to be noticed: restart the server to have the folder tried at once.
- **A client that goes silent no longer holds on to the server.** A request whose body
  stops arriving is ended after two minutes, and a processor then sends its result again.
  A response that nobody reads is let go after ten minutes in which nothing more could be
  sent, together with its file and, on a cloud library, the copy of the volume kept on
  disk for it. On Linux, a client that still takes what was sent before gets more time. A
  link slower than that can still be cut off; whether the download then goes on from
  where it stopped is up to the client. This is about whoever is connected to Bunko:
  behind a proxy, that is the proxy. If you copied the nginx settings from the
  documentation, add `proxy_buffering off;` to the `location` that passes requests to
  Bunko, or a slow client can lose the download of a volume larger than 1 GiB.
- **A page left open piles up fewer requests.** The catalog's OCR status, the admin
  panel's storage, status and processor cards and the app's dashboard and log view ask
  for one update at a time and pause while the tab is hidden (the log view goes on while
  followed). While the server does not answer, the OCR status, the processor cards, the
  dashboard and the log view ask less often; the storage and status cards keep their
  usual pace. The admin panel's update check and the job and install progress still poll
  as before. The catalog's front page no longer waits for OCR progress it does not show.
- **A queue page in a hidden tab no longer keeps growing** in memory.
- **The app's log view shows the log you picked.** A slow answer for the log picked before,
  or its error, could replace it.
- **The console logs of a server or processor started from the desktop app, the tray or
  the setup page are no longer a second copy of `server.log`.** `serve-console.log`,
  `processor-console.log` and `tray-*-console.log` now get warnings, failed starts and
  crashes, and everything else only while `server.log` cannot be written. `-v` and
  `MOKURO_LOG` still send more there. Docker, systemd and macOS agent logs are as before.
- **On Windows, a server started without the tray came back only most of the time after a
  restart** (another library chosen, an update applied). The new server could meet one of
  its databases, or of a connected library's, while the old server was still closing it,
  and stopped with "disk I/O error". It now tries again for a few seconds.
- **Windows: corrections can be saved for a volume of a cloud library whose name Windows
  does not take,** such as `Who?`, and a library with results for such a volume can be
  disconnected with an export. In Bunko's own folder for the corrections, the character is
  written as `␛` and three digits.
- **Windows: the portable version keeps its copy of ONNX Runtime in its own `data`
  folder**, however you start it. If that folder cannot be written to, the copy stays in
  your user profile, as before.
- **An analytics file moved aside as damaged is no longer deleted.** When
  `analytics.sqlite` cannot be read, the server renames it and starts a new one. It used
  to delete the renamed file after a while, and any other file with such a name. Now
  `mokuro-bunko doctor` lists them with their size, and you decide. Such a file can hold
  visitors' IP addresses for longer than `analytics.retention.ip_days`. 0.8.0-beta.3 and
  earlier still delete them, so move them elsewhere before you go back to one.
- **Analytics kept in memory** (when their file cannot be opened) hold their daily and
  hourly figures for a day or two, whatever the retention settings say. They used to
  grow for as long as the server ran. Reading progress is still kept for all of that time.
- **The outbox figure of the storage API and of `mokuro-bunko library status` counts every
  file in the outbox folder.** It left out the copies of uploaded and refused files. A folder
  that cannot be read is given as unknown, not as empty. The uploads that wait to be sent,
  which is what `outbox_max_gb` limits, are given beside it (`waiting_bytes`), and
  `library status` prints the limit against those.
- **A start that cannot read all records of the outbox keeps the files no record names.** It
  used to delete them.
- **Signing in with very long made-up names no longer keeps those names in memory** until
  the attempts are forgotten.
- **On older Linux systems (cgroup v1), a memory limit set on a parent group now counts**
  when Bunko works out how much memory a machine has.

## [0.8.0-beta.3] - 2026-12-20

The full program now starts on older processors without AVX2, such as many Celeron
and Atom boxes. On AMD graphics cards, OCR no longer slows down at each new page size,
and its worker no longer stops now and then while it loads a model. A machine
starts reading after a short estimate instead of waiting for the full benchmark. A
cloud library no longer fills a small disk. Once every model is measured, the fastest
run first. The Vulkan pack drops WebGPU, and the server and OCR use less memory.
An installed beta.2 OCR pack keeps working: updating downloads no new pack. The
speed-ups inside the pack come with a new one (`mokuro-bunko install-ocr --force`).

### Changed
- **The Vulkan pack now carries only ncnn, and only for machines no libtorch pack covers.**
  - A machine with a GPU that the CUDA or ROCm pack covers now reads with that pack
    only. It no longer downloads the Vulkan pack or its models, and the Vulkan runtimes
    are no longer benchmarked or kept as a fallback there. If that pack cannot start,
    OCR reads on the CPU, as it does on any machine whose GPU route fails. A Vulkan pack
    already installed there is no longer used.
  - Such a machine's other GPUs (a Ryzen's integrated graphics beside a covered Radeon,
    Intel graphics beside a covered GeForce, an older AMD card) stay unused.
    `ocr.backend: vulkan` reads with ncnn on all of them instead. A model pinned to
    such a second GPU waits, as for any GPU the machine no longer reports: set its pin
    to automatic or the CPU, or set `ocr.backend: vulkan`.
  - A machine with no covered GPU (AMD Polaris, Vega and RX 5000 on Linux, AMD and Intel
    on Windows, NVIDIA with a driver too old for the CUDA pack) still gets the Vulkan
    pack automatically, which now runs ncnn alone.
  - `ocr.backend: vulkan` still forces the Vulkan pack on any GPU it can drive.
  - Both only on a processor with AVX2 and FMA: on an older one no backend pack is
    used at all (see "The full program now starts on older x86-64 processors").
  - WebGPU, the pack's second runtime, is gone, so the pack no longer ships Dawn.
    A Vulkan pack installed with beta.2 keeps working and is asked for ncnn only; it
    still carries Dawn and its ONNX Runtime until it is replaced
    (`mokuro-bunko install-ocr --force`).
    A config that still says `webgpu` as `ocr.backend` loads, is read as `vulkan`,
    and logs one line saying so. A benchmark result that picked WebGPU is no longer
    used: the benchmark runs again, or the default applies.
  - `ocr.vulkan_backends` is no longer a setting, nor its variables: the library's
    `MOKURO_OCR_VULKAN_BACKENDS` and the processor's `MOKURO_VULKAN_BACKENDS`. A config
    that still has it, whatever it lists, loads, logs one line and ignores it.
  - Where ncnn fails its self-test on a GPU, that GPU reads on the CPU. A read that
    fails during a volume ends that OCR session without saving the volume, which is
    tried again later, on the CPU.
- **Automatic tuning looks at its own results again.** With `ocr.autobench` on (the
  default), a machine's automatic tuning is no longer kept forever. Each case below
  runs the usual automatic benchmark again:
  - When a machine's number of lanes changes. The worker counts found for the old
    number are not used meanwhile, and the admin page shows the ones in force.
  - When the tuning was checked by older benchmark evidence than this server asks
    for, which includes all tuning from before this release. The old settings keep
    working until a new result has been checked, and that result then replaces them,
    a device choice included. A processor that cannot give the newer evidence is not
    asked again until it is updated.
  - When the tuning is more than 30 days old. This happens only while the machine
    has nothing else to do, and at most once a day. Work that arrives meanwhile waits
    for it, as for any automatic benchmark.
  - The admin page says why an automatic benchmark runs again. Settings you set
    yourself are never changed, and a benchmark you run by hand does not count as a
    new automatic search.
- **A value set on a generation now wins over an automatically found one, on every
  machine.** A worker count, queue size or device set on the row is used even where
  an automatic benchmark stored its own table for that machine; clearing the field
  means no value is set, and the automatic one applies. Before, a remote machine's
  automatic table hid the row's value until the row's recipe changed. On this server
  the same was true of a table saved before the row had values of its own. When the
  row sets a device for a stage that the automatic benchmark did not choose for it,
  none of the automatic worker counts and queue sizes are used there. A table saved
  for one machine with **Save for …** still replaces the row's table whole, as before.
  With `ocr.autobench` off, nothing changes.
- **Preset cards now compare relative speed and coverage.** The OCR preset picker
  (setup, setup again and the admin page) says what each preset adds and shows its
  processing time on a CPU and on a GPU as steps relative to the other presets; the
  fold is now “Compare models and licenses”. Benchmark your library to see local
  times: the admin card's “This computer” estimate stays the only time shown. On a
  server that does OCR itself, a preset not yet measured here says so; a server that
  leaves OCR to processors shows only the comparison. The paddle-manga CPU note and the
  Vulkan fallback reasons in the admin page and `doctor` state the rule without test
  figures.
- **Once every model of a preset has a measured speed, the models run fastest
  first.** The speeds are the ones the admin panel's presets section shows for each
  model. Bunko adds up the speeds of all machines that have measured that model. A
  machine's benchmark counts when it has one, its recent processing speed otherwise,
  and a machine that is offline now still counts with its last known speed. Until
  every model of the preset is measured, and always for Custom, the models run in the
  order of the list. Bunko then keeps the current order until a model is about a tenth
  faster than the one just ahead of it; then it sorts all models by speed again (equal
  speeds keep the list's order).
  - **Behaviour change:** a faster additional model can now run ahead of the main
    one. A volume's main `.mokuro` file, and the character counts that come with
    it, may then arrive after the faster model's file.
  - The configuration is no longer rewritten when speeds change (it used to be
    re-sorted every 20 seconds). File names, the reader's layer order and the
    editor keep the order you set. A change of order cancels nothing that is
    running.
  - The admin panel's preset list and the queue page show the models in the order
    they run and say why. An older preset of several models that the list still
    holds is shown by its own name instead of as Custom, in the admin panel and in
    setup; keeping it in setup keeps it.
- **A machine starts OCR after a short first estimate instead of the full
  benchmark.** The first time a row runs on a processor of this release (or on
  this server), the machine takes one short measurement at the settings it
  already has, shows it as "about N pages a minute" (an estimate, with nothing to
  apply, stored nowhere), and starts the row's volumes. The full benchmark
  follows after its first volume, or as soon as it has nothing else to do, and
  replaces the estimate. The estimate is an average over a few seconds of real
  work, so a pause during those seconds lowers it (the pause between two passes
  over the sample is not part of the measurement). A pipeline too slow or too
  uneven for one gets no estimate, and the pages say so and where full tuning
  is. A benchmark by hand takes the estimate's place. Behaviour change: the machine
  drains once for that full benchmark after its first volume (the volumes it has out
  finish, then the benchmark runs). A benchmark by hand, and any processor of an
  earlier release, get the full benchmark first, as before.
- **A benchmark is kept only when its search finished.** A processor says whether
  its search finished and which pools it searched; the server keeps a result only
  when it answers the benchmark it sent, carries the evidence version the server
  asked for, is complete, sets only stages of the row, `cpu` or `gpu:<n>` devices,
  1 to 64 workers a stage and a known precision mode, and is still for the row's
  recipe and the machine (its devices and host). A search cut short (or one whose
  GPU runtime changed between trials), a result with a missing or unsupported
  evidence version, or one for a recipe edit that was not saved when it was asked
  for is shown as measured, labelled, and changes no setting, for good. A worker
  pin changes only where its own pool was searched; a device pin is replaced only
  where the machine could not run the stage there. Apply asks the server again
  when clicked. A failed automatic benchmark is asked for again after a growing
  wait instead of never; an automatic benchmark waits for the volumes a machine is
  reading instead of cancelling them, and is decided again when that wait ends;
  and a benchmark waiting for its turn no longer holds an update.
- **OCR and the server use less memory, and some paths are faster.** This is a
  memory and speed pass over the PP-OCR, VLM, Torch and ncnn pipelines, WebDAV, the
  library index, the OCR queue, analytics and the catalog. It gives the same OCR
  output and the same answers as before. Backend packs keep the same interface, so
  an installed 0.8.0-beta.2 pack (libtorch or Vulkan) keeps working and an update
  downloads no new pack.
  The speed-ups inside the pack (the libtorch and Vulkan recognizers) reach a pack
  installed with this release: a new install, or `mokuro-bunko install-ocr --force`.
  - CharSpot NMS skips IoU calculation for boxes separated on either axis when all
    batch coordinates lie within the finite non-overflowing bound, falling back to
    the full reference path otherwise.
  - AnimeText area downscaling uses exact checked integer accumulation on unit-weight
    spans and peeled four-column `f64x4` accumulation on fractional scales, keeping
    bit-identical canvas bytes.
  - PP-OCR CTC row argmax scans blocks with ordered greater-than masks against the
    current maximum instead of per-block horizontal reductions, keeping exact class
    and probability bits while staying compatible with the browser package.
  - WebDAV cached `Depth: infinity` listings build a signed-in account's progress and
    personal correction tails in one blocking job and reuse the owned tail buffer with
    a bounded pool of reset level-6 deflate encoders for identical gzip output.
  - WebDAV `PROPFIND` parses valid `Depth` headers without allocating, renders simple
    single-resource (`Depth: 0` and single-file) XML inline to save the rendering
    blocking hop, and serves small uncompressed `Depth: 1` listings in one bounded pass
    without a deflate/reinflate round trip.
  - WebDAV local `GET` and range responses right-size their streaming read buffers to
    the requested length (up to 64 KiB) while keeping reads lazy after headers.
  - WebDAV `PUT` skips the no-op writability dispatch on local-only deployments, fuses
    non-history post-lock existence and writability checks into one job when a remote
    store is mounted, and computes local post-hook `ETag`s inside the follow-up job
    with independent failure recovery.
  - WebDAV reads and catalog cover lookups resolve unique folded names directly from a
    remote library's live index and reuse pure Unicode fold maps over freshly verified
    local listings, keeping every reachability, symlink and shadowing check live.
- **The server's web pages and their scripts revalidate instead of downloading
  again.**
  - `/_static` and `/catalog` answer with an `ETag` and send 304 for a matching
    `If-None-Match`. Their `.js`, `.css`, `.svg` and `.json` files go gzip-compressed
    to clients whose `Accept-Encoding` takes gzip, and carry
    `Vary: Accept-Encoding`.
  - The admin, login and queue pages and the desktop app's pages now carry an `ETag`,
    and `Vary: Accept-Encoding` on those four file types. They are still sent whole,
    uncompressed and without 304.
- **The catalog does less work when you search, sort or return to the series
  list.** All matches appear immediately. The catalog skips one-second ETA
  updates in hidden tabs and refreshes the estimate when you return.
- **The main database's write-ahead log is held to 8 MiB** after each checkpoint,
  as the analytics database's already was, instead of keeping the largest size it
  ever reached.
- **A cloud library's cache budgets are sized to the disk.** `cache_mb`, `spool_gb`,
  `outbox_hold_mb` and `outbox_max_gb` are no longer fixed at 1 GiB, 4 GiB, 2 GiB and
  8 GiB when not set: each is a share of the disk Bunko's data is on, at most the old
  value, so they fit a 10 GB disk (a disk whose size cannot be read at start keeps
  the old values; one that cannot be read later keeps the sizes it had). Bunko also
  keeps 5 % of that disk free (between 256 MiB and 2 GiB): when the store opens and
  before it writes, it deletes unused cached archives, then cached small files; if
  that is not enough it serves without caching, holds new OCR work and refuses
  uploads with `507`. A value equal to the old default counts as not set, and
  `config set` says so. `mokuro-bunko doctor` checks the disk. See "Disk space for a
  cloud library" in `docs/configuration.md`.
- **Compiling a long series builds volume-cover ownership indexes once per folder**
  instead of rescanning the folder listing and rebuilding ownership for each volume
  (individual cover resolution and stat still run per volume).
- **Series queue HTTP ETags hash directly from the rendered body** without cloning
  the queue map or buffering a second JSON copy.
- **Series facts and community JSON columns parse directly from SQLite row buffers**
  when valid UTF-8, avoiding intermediate string copies while keeping U+FFFD
  replacement for invalid bytes.
- **Saving series facts formats synonyms directly from the borrowed slice**
  through the shared Python JSON array formatter without cloning the array.
- **Repeated `/catalog/api/library` gzip responses reuse the last compressed
  payload** when the freshly built JSON bytes match exactly and the combined key and
  compressed entry stays within its memory cap, while still seeing cross-process
  database writes and recovering immediately after database errors.
- **Qualifying unsealed sidecars skip full seal JSON parsing** via a lexical pre-scan
  derived from the seal reader's own escape grammar, preserving exact handling of
  Unicode-escaped keys (including signed escapes), BOMs, non-standard JSON numbers,
  and duplicate blocks.
- **Sidecar facts extraction streams the Python-JSON reader** without building page
  block trees or per-page vectors in memory while keeping full `serde_json::Value`
  parsing on the stamp pass and validating every skipped token with the Python
  reader's own grammar, numeric bounds, and nesting limits.
- **Dependencies are up to date.** bcrypt 0.19 (passwords set with any earlier
  release, 0.5.x included, sign in as before) and nine smaller updates, plus the image
  the libtorch packs are built in.

### Fixed
- **AMD GPUs no longer slow down on each new page size.** The ROCm library that runs
  the convolutions used to try several methods for every new input shape before using
  one, so the first pages of each new size were slow, and a benchmark on a fresh card
  could put the work on the CPU. The backend now sets `MIOPEN_FIND_MODE=FAST` unless
  you set it yourself, and the library uses its own choice for a new shape at once.
  This works with the pack you have: the program sets it before it loads the ROCm
  pack, a beta.2 pack included. Some models read slower this way once the card is
  warmed up; set `MIOPEN_FIND_MODE=NORMAL` to keep the search.
- **The OCR worker no longer stops now and then on an AMD card while it loads a
  model.** While a model was being copied to the card, the system could take back
  memory the copy was still reading. The card then stopped the OCR worker, which
  started again by itself; nothing was lost. The backend now sets
  `GPU_PINNED_MIN_XFER_SIZE` unless you set it yourself, so these copies go through
  the runtime's own buffers, as fast as before. Like the setting above, this works
  with the pack you have, a beta.2 pack included.
- **The full program now starts on older x86-64 processors.** On a CPU without
  AVX2 (for example a Sandy Bridge or older Intel Core, or an Atom or Celeron), the
  Windows and Linux full builds stopped before printing anything, even for
  `--version`, because the ONNX Runtime library they were built with needs a newer
  CPU as soon as the program loads. They now carry Microsoft's own ONNX Runtime build
  (the same version), which runs on any x86-64 CPU and picks its fast code paths on
  newer ones, and load it the first time OCR needs it. ppocr-manga, charspot-small and
  nar-small run on such CPUs. The libtorch backend packs need AVX2 and FMA, the CUDA
  and ROCm ones too (their code for the processor is built for newer CPUs), and the
  Vulkan pack is not used on such a CPU either. So there no pack is chosen,
  suggested, installed or opened, whatever the graphics card, and a forced
  `ocr.backend` (cuda, rocm or vulkan) or `install-ocr --variant` says why and
  installs nothing. hayai-nova and paddle-manga, which need a pack, are refused with
  a sentence that says so: they need a processor on another computer. Their files
  are not downloaded, and neither the install nor an update waits on them or fails
  for them. Nothing changes in the downloads, the Docker images or updates. On
  Windows the library is written once to `%LOCALAPPDATA%\mokuro-bunko\onnxruntime\`.
- **A cloud library no longer fills a small server's disk.**
  - The library index kept a 256 KiB copy of the end of every archive it had read,
    where only the archive's directory (usually a few KiB) was needed. On a large
    library this made the index grow to gigabytes. It now keeps only the
    directory, compressed. Rows written by earlier builds are trimmed and compressed
    in the background, in
    small steps that need almost no free space and resume after a restart. The file
    is then rewritten once to give the space back, when there is room for it; until
    then the storage status says how much room that takes. The file shrinks once no
    request still reads the old one.
  - `outbox_hold_mb` and `outbox_max_gb` were ignored: the outbox always used
    2 GiB and 8 GiB. They now apply.
  - New OCR work was never held while the outbox was over `outbox_hold_mb`, as the
    documentation said it was. It now waits until the outbox drains, and also while
    the disk is under the free space Bunko keeps; the queue says why
    (`storage-outbox-full`, `storage-disk-low`).
- **A full disk no longer turns into server errors.** When a write fails because
  the disk is full, Bunko frees cached files and tries once more. If there is
  still no room, reads go on without caching, OCR waits, and uploads are answered
  with `507 Insufficient Storage` instead of `500` (an upload that states its length
  is refused before the server reads its body, and the message says it is the
  server's disk, not the library storage). Everything resumes by itself once there
  is room, without a restart. The admin panel and `mokuro-bunko library status` show the
  disk's state.
- **The admin panel shows an update under way instead of offering it again.** While
  an automatic update waited for running OCR volumes, downloaded or restarted the
  server, the Updates card on the Status tab still showed "Update and restart", and
  a click answered with an error ("An update is already being applied") although
  nothing was wrong. The card now reads the update's state again while the tab is
  open and says how far it is: waiting for the running volumes (how many) to finish,
  downloading and installing, restarting. The button is gone meanwhile, also when the
  update was started from another tab. A click that comes just too late says the
  update is already being installed. When the server is back, the page loads again
  and shows the new version. The server log now notes each refused update request
  and why.

## [0.8.0-beta.2] - 2026-12-14

A small follow-up to beta.1: a fix for OCR on NVIDIA cards, a fix for updates on
Linux, the dependency updates that had been waiting, and the package Mokuro
Reader's in-browser OCR is built from. Updating downloads this release's OCR pack
once, whichever pack you use (CPU, NVIDIA, AMD or Vulkan): beta.1's NVIDIA pack lacks
libraries its models need, and a release opens only the packs of the releases that
build the same one. The NVIDIA pack takes about 0.45 GiB more disk space than
beta.1's (2.96 GiB instead of 2.50 GiB on Linux, 2.28 GiB instead of 1.87 GiB on
Windows); a new install downloads the same amount as before. Updating from beta.1's NVIDIA
pack downloads the new pack and NVIDIA's cuDNN package again (about 0.7 GB together);
the other NVIDIA libraries are taken from the installed pack.

### Added
- **Mokuro Reader's in-browser OCR comes from bunko.** Every release carries
  `bunko-web-<version>.tar.gz`: Bunko's PP-OCR page reader and line layout compiled to
  WebAssembly, which Mokuro Reader builds its in-browser OCR from (it is not a download
  for people). The crate, `crates/bunko-web`, is brianhvo02's
  ([#145](https://github.com/Gnathonic/mokuro-bunko/pull/145)); `cargo xtask web-pack`
  builds the package, and CI builds it for every pull request.

### Changed
- **Dependencies are up to date.** The larger moves are quick-xml 0.42, sha2 0.11,
  rand 0.10 and tokio-tungstenite 0.30 (for the processor's connection), with 17
  smaller ones, plus the Android build tools and the image the libtorch packs are
  built in. WebDAV answers are unchanged for well-formed requests. A request body
  that is not valid UTF-8, or that declares more than 128 namespaces at once, is now
  refused as malformed.
- **Tested with Mokuro Reader 1.12.2.** The interoperability tests (local and synced
  folders, Google Drive, OneDrive, MEGA and rclone) now run against the released reader.

### Fixed
- **OCR on a computer with an NVIDIA card no longer stops on the first page.** With
  beta.1's NVIDIA OCR pack, the OCR layers that find text blocks with AnimeText
  (charspot-small, nar-small, paddle-blocks) stopped the OCR worker on the first page
  of every volume; on Windows the error was "this server's OCR worker stopped
  unexpectedly (exit status -1073740791)". These models use NVIDIA's cuDNN libraries,
  of which the pack carried only the first. The NVIDIA pack now carries all of them,
  Bunko makes sure Windows finds them, and updating installs the new pack. A pack
  that still lacks them reads those layers on the CPU instead of stopping. hayai-nova
  and ppocr-manga were not affected.
- **An update on Linux no longer fails now and then with "Text file busy".** The
  updater starts the program it has just written. If another part of Bunko started
  a process at that moment, Linux could refuse to run the new file, and the update
  failed until the next try. Bunko now starts it again for up to two seconds.

## [0.8.0-beta.1] - 2026-12-13

Bunko can now manage a library in a synced folder or directly on a cloud
provider. The setup wizard guides you through connecting your library,
choosing OCR models and setting up this computer. You can run it again
from Settings to change providers or switch to hosting.

- **Large libraries** show the number of items and volumes found during
  setup. Once the file list is ready, OCR can start while Bunko imports
  series details. The queue shows when Bunko is still checking volumes.
- **OCR presets** compare the results of different models on the same
  Japanese text samples. You can switch between their results in Mokuro
  Reader when one model misses a word.
- **Before upgrading**, back up your library and Bunko data. Review the
  changes to file names below and the [known limits](#known-limits),
  especially if your cloud folder contains duplicate names.
- **Switching a personal library to hosting** moves personal reading data
  to the administrator's account. If that data conflicts with existing
  files in the administrator's user folder, Bunko replaces that folder.

### Breaking
- **Library names are case-insensitive and case-preserving on every host, with no
  probing.** Linux (case-sensitive or casefold), macOS, Windows, SMB mounts and every
  cloud store behave the same: a name that differs only in case from an existing
  entry addresses that entry. Two names are one when any of those hosts would make
  them one: full Unicode case folding and canonical normalization, so `Straße` and
  `STRASSE`, `ſ` and `s`, `ς` and `σ`, `ı` and `i`, and a decomposed and a composed
  `é` are one name too, and the Unicode default-ignorable characters do not count
  (zero width space and joiners, direction marks, variation selectors, the soft
  hyphen, the Hangul fillers: Linux casefold drops them all), so `Vol 1` with one of
  them in it is `Vol 1`. Whether a name exists, and which entry it addresses, is
  decided from folder listings, never by opening the name and seeing what the host
  answers. Bunko makes no second spelling of a name: a PUT, or a COPY or MOVE
  destination, whose folder lists the name only in another spelling (one a concurrent
  request made after this one was resolved, or one of the caller's own corrections
  listed beside it) answers 409 `case-variant` (sent again, it reaches that entry), and
  an MKCOL of such a name answers 405, on every host. Where a case-sensitive disk
  already holds two spellings of one name (made outside Bunko or before 0.5.3), every
  request, the exact spelling of the other included, reads one of them: the
  byte-smallest locally, the spelling a cloud store's case merge keeps there. The
  others are hidden, and so are the files of a hidden archive: the sidecars, layers,
  cover, `.nocover` and account corrections its exact stem names (`v.mokuro`,
  `v.fast.mokuro`, `v.webp`, `v.edit.mokuro` for a hidden `v.cbz`); a read of one
  answers 404. Each such set is **frozen** until it is merged (by hand, or by a cloud
  store's case merge): every member, the one in use included, every file sidecar names
  rule v1 gives or would give to an archive of the set (or to an archive whose own
  files are such a set: `Vol.cbz` beside `VOL.mokuro` and `vol.mokuro`), and everything
  inside a member folder. A PUT, DELETE, MKCOL, COPY, MOVE (from or onto), PROPPATCH or
  LOCK of any of them answers 409 naming the set, new names included (`v.mokuro.gz`,
  `V.hayai.mokuro`, an account's `V.edit.mokuro`, and a new volume whose own files would
  take one of the set's: `V.edit.cbz` beside a held `V.edit.mokuro`), however the path
  spells it (`S/./V.mokuro` and `%2E` segments too), and so does a DELETE, COPY or MOVE
  of a folder holding a set, or onto one (a MOVE of such a folder no longer takes it
  along). Bunko itself does nothing there either: no OCR is owed or installed, no
  upgrade, no cover or `.nocover`, no orphan, kept-layer or corrupt-sidecar sweep, no
  correction adoption, no `series.json`, and no upload, OCR or identity record is
  re-keyed or dropped. Reads keep serving the one in use. `doctor` and the startup log
  name each set, with the files it holds, and the merge (MIGRATING-0.7). Sidecar names
  rule v1, shared with Mokuro Reader, is unchanged: a sidecar belongs to the archive
  whose stem it spells up to NFC and lowercase, and a layer id is matched exactly. A
  file that is one name with a volume's OCR, cover or layer file only by the wider
  fold (`STRASSE.mokuro` beside `Straße.cbz`) or only by the id's case
  (`Vol.FAST.mokuro`) is not that volume's, and Bunko writes none beside it either (it
  would be a second spelling): that volume owes no such OCR or cover. A folder spelled
  like a volume's OCR file or cover (`v.MOKURO/` beside `V.cbz`) takes that name the
  same way. Whether a volume has a cover or a `.nocover` marker, and the cover size in
  `series.json`, come only from a file its folder lists for it.
- **The reader's per-user names are reserved in any spelling.** `History/`,
  `Goals.json`, `Volume-Data.json` and the like are the caller's own `history/`,
  `goals.json` and `volume-data.json`, never library paths. A series folder spelled
  like one is hidden until it is renamed (`doctor` names it): WebDAV never shows it,
  and the catalog neither lists it nor serves its page, covers or manifest (404). In
  a cloud library the progress user's own entries are the canonical `history/`,
  `goals.json`, ... in the cloud folder; while that folder holds one only in another
  spelling (a `History/` from 0.7), that entry is the name, and the progress user's
  writes to it are refused (409) until it is renamed, never written beside it. Under
  `users/<u>/` a `Goals.json` or `History/` made by hand is the account's own
  `goals.json` or `history/`, read and written in its spelling, on every host, while it
  is the only spelling there; beside the `goals.json` or `history/` Bunko wrote it is a
  stray, never read or written. Nothing
  Bunko does on its own touches a series spelled like a per-user name (no OCR, covers,
  sweeps or correction adoption).
- **No `thumbnails/` folder in the library.** Every start made an empty
  `library/thumbnails/` (0.5.2's cover cache; covers have long lived beside their
  archives). 0.8 makes none. The first 0.8 start removes the empty one an earlier
  release left (once: the storage folder then holds `.legacy-thumbnails-checked`);
  one that holds anything, or sits beside another spelling of it, stays as an
  ordinary folder. After that `thumbnails` is no
  special name, in any spelling, on any store: a series `Thumbnails/` is a series like
  any other, where before a request for it reached Bunko's own folder on a local disk,
  and an empty `thumbnails/` series made later stays across restarts, on a local
  library as on a cloud one.
- **Series have owners, and an uploader controls only what is its own.** The account
  that creates a series folder owns it. An `uploader` account can no longer add files
  or folders to a series another account owns, in any spelling of the folder that
  reaches it (`STRASSE/` for an owned `Straße/`); it adds new volumes to a series nobody
  owns, as before. It can no longer add or replace a cover, an OCR file, a layer file
  or an archive named after a volume it did not upload, unless it owns the series. A
  file is named after a volume by sidecar names rule v1 and by the wider filename fold
  alike (`STRASSE.webp` and `Vol1.mokuro` with a zero width space in it are named
  after `Straße.cbz` and `Vol1.cbz`), and an uploader must control every volume either
  names. The series owner may add, replace and delete any file in the series, whoever
  added its volume, and may delete the series folder, but for a case-variant group
  frozen there (409 for everyone) and the accounts' own corrections
  (`<Volume>.edit.mokuro`), which stay each account's own: a request for one is never
  sent to a file that is only one name with it by the wider fold. No uploader adds an archive named like a volume's correction or curated
  layer (`V.edit.cbz`, `V.curated.cbz` beside `V.cbz`), that volume's own uploader
  included. Editors and admins are not limited. This closes a way for an uploader to
  take over another account's volume with an archive named after it (`V.curated.cbz`
  beside `V.cbz`, or `Title.cbz` beside `Title.v01.cbz`).
- **`series.json` updates need the series' owner.** An uploader may submit them only
  for a series it owns; being the only uploader of every volume in it is no longer
  enough. A `series.json` update for a series folder a case-variant group freezes (a
  member folder, or a `series.json` listed in two spellings) answers 409, as WebDAV
  writes there do.
- **`series.json` and `catalog.json` are recognised in every spelling the filename
  fold joins**, not only in any ASCII case: `ſeries.json`, `series` + a zero width
  space + `.json`, `CATALOG.json` with a variation selector are those files on every
  host, so a PUT of one is a metadata update (or refused as compiled) and never makes
  a raw file the compiler then reads as the series' facts.
- **No name the filename fold ties to a volume's files without rule v1 doing so is
  written.** Every host makes `STRASSE.mokuro` one name with `Straße.mokuro`, the OCR
  file of a listed `Straße.cbz` (likewise `ı.webp` beside `i.cbz`, a non-final `σ`
  beside a final `Σ`, a name with a default-ignorable character in it, a layer id in
  another case: `V.EDIT.mokuro`), but sidecar names rule v1 does not give it to that
  volume. A PUT, MKCOL, PROPPATCH or LOCK of such a name, or a COPY or MOVE onto it,
  answers 409 (`ambiguous-name` in a PUT's verdict) for every account; so does a name
  only the fold gives a `.cbz`, `.mokuro`, `.mokuro.gz`, `.webp` or `.nocover` ending
  (`V.mo` + a Kelvin sign + `uro`). Reads, DELETE and a MOVE away still work on one
  already there, and so does the repair: a MOVE that only respells it as the name the
  volume's file has (`STRASSE.mokuro` to `Straße.mokuro`, `Vol1.webp` with a zero width
  space to `Vol1.webp`, `V.Fast.mokuro` to `V.fast.mokuro`), by an account that may
  MOVE, on every host (a case-variant group still freezes it). An archive is never
  refused for such a name already listed beside it
  (made before the volume, by hand, or by 0.7): a new or replaced `Straße.cbz` beside a
  `STRASSE.mokuro`, or `V.cbz` beside a `V.EDIT.mokuro`, is written as before. The
  stray then counts as that volume's for who may write or delete it (an account that
  does not control the volume, its maker included, no longer may), Bunko writes no file for the volume in
  its place, and on a local library `doctor` names it with the volume ("Ambiguous name").
- **No name the filename fold makes one with a correction or the curated layer is
  written, its volume listed or not.** `V.ed` + a zero width space + `it.mokuro`,
  `V.edıt.mokuro` (a dotless i), `V.EDIT.mokuro`, `V.Edit-2.mokuro`, `V.Curated.mokuro`
  are one name with `V.edit.mokuro` or `V.curated.mokuro` on every host, but sidecar
  names rule v1 (layer ids exact) reads no such layer in them: such a file could only
  ever stand in for an account's own correction or the shared layer. A PUT, MKCOL,
  PROPPATCH or LOCK of one, or a COPY or MOVE onto one, answers 409 (`ambiguous-name`)
  for every account, before the volume exists too (where before it was written, and
  then, once the volume came, every account's request for its own `V.edit.mokuro` read
  and wrote that file: readers got its maker's bytes and their saves were refused). A
  dotted volume's own primary (`V.EDIT.mokuro` beside `V.EDIT.cbz`, rule 4) is not such
  a name. Nor is an archive written whose OCR file could only be one, `V.cbz` listed or
  not (`V.ed` + a zero width space + `it.cbz`, `V.edıt.cbz`, `V.cura` + a zero width
  space + `ted.cbz`; nor that OCR file beside one made by hand); `V.EDIT.cbz` is
  governed as before. One already there (by hand, or from an earlier release) never
  stands in for the layer: a request for `V.edit.mokuro` is each account's own
  correction, written to its own copy and never refused for what the library lists, a
  request for `V.curated.mokuro` never reads it, and a curated publish beside it (or,
  on a cloud library, the progress user's own correction, which is the cloud folder's
  file) answers 409 naming it; on a local library `doctor` names it ("Ambiguous
  name"). The other ids reserved
  for OCR generations (`original`, `gcv`, `updated-ocr`, `tr-*`) are ordinary layer
  files to WebDAV, as before.
- **One volume name per filename fold, first come, first served.** An archive's
  volume name is its stem with every trailing `.<id>` cut off whose id the filename
  fold reads as `edit`, `edit-<n>`, `curated` or `curated-<n>` (`STRASSE.curated.cbz`
  is a volume `STRASSE`'s, `X.ed` + a zero width space + `it.cbz` is `X`'s, `Vol 1.5.cbz`
  and `V.fast.cbz` are their own). Two archives in a folder are one volume name, as on
  a case-insensitive disk, when their volume names fold alike but are not spelled
  alike byte for byte (`STRASSE.curated.cbz` and `Straße.cbz`, `Volſ.curated.cbz` and
  `Vols.cbz`, `ıX.curated.cbz` and `iX.cbz`, `X` + a zero width space + `.edit.cbz` and
  `X.cbz`, `v.curated.cbz` and `V.cbz`), or when the OCR file of one, `<s>.mokuro`, is
  one name by the fold with a layer of the other, `<t>.<r>.mokuro`, that rule v1 gives
  to the other archive and not to the first, the layer named as a client names it,
  from `<t>` as spelled (`X` + a zero width space + `.cbz` and `X.5.cbz`: layer `5` of
  the first is the primary of the second on every host; `Q.cura` + a zero width space
  + `ted.curated.cbz` and `Q.curated.cbz`, `Q.edıt.curated.cbz` and `Q.edit.cbz`: the
  primary of the first is the curated layer of the second; `ΟΔΟς.gcv.cbz`, with a final
  sigma, and `ΟΔΟΣ.cbz`: rule v1 lowercases a sigma by its place in the stem, so
  `ΟΔΟΣ.gcv.mokuro` is the second's layer `gcv`, one name with the first's primary;
  `V.cura` + a zero width space + `ted.cbz` and `V.cbz`). A personal layer (`edit`,
  `edit-<n>`) makes no pair: each account's correction is kept in its own copy, never
  in the library (`V.ed` + a zero width space + `it.cbz` beside `V.cbz` is not one, and
  Bunko creates no such archive anyway). Where rule v1 itself reads the layer name as
  the first archive's primary (`V.5.cbz` and `ΟΔΟΣ.gcv.cbz` beside `V.cbz` and
  `ΟΔΟΣ.cbz`), or reads one volume spelled alike (`V.curated.cbz` beside `V.cbz`,
  governed by `V`'s uploader as before), and for two spellings of one whole name (a
  case-variant group), there is no such pair. An upload of an archive that is not
  listed yet, or a COPY or MOVE onto one (a MOVE inside the folder judged without its
  own source), answers 409 `ambiguous-name` when it would be one volume name with a
  listed archive, whichever was there first, for every account the rest of the rules
  let through, the volume's own uploader and editors included (it got 403 before for
  a `STRASSE.curated.cbz` beside its `Straße.cbz`). This is asked when the request
  arrives and again from the folder as it is right before the archive lands (a PUT's
  publish, once its body is read and checked; a COPY's or MOVE's rename), one archive
  landing per folder at a time: an upload held open while another archive of that
  volume name lands is refused when it finishes and nothing of it stays, and of two
  such uploads finishing together only the first to land is published. Before, the
  later archive was written, and then its own curated, edit and OCR writes were
  refused, and the earlier archive's uploader could no longer delete or replace it.
  The first archive stays its uploader's to replace, delete or move as before. A pair
  already listed (made before this release, or outside Bunko) is read as before; a
  PUT, MKCOL, PROPPATCH or LOCK of any other name either archive governs by rule v1 or
  the wider fold (its OCR file, layers, cover, `.nocover`, a curated publish, a name
  nested under it), or a COPY or MOVE onto one, answers 409 `ambiguous-name` naming the
  pair, for every account, until one of the two archives is renamed or deleted. Each
  archive of such a pair is governed by rule v1 alone, so whoever controls it by rule
  v1 replaces, moves and deletes it (the wider fold no longer hands `X` + a zero width
  space + `.curated.cbz` up to the `X.cbz` beside it, which locked both accounts out of
  it). An account's own correction still goes to its own copy (on a cloud library the
  progress user's, the cloud folder's file, is refused too). On a local library
  `doctor` names each pair ("Ambiguous volume names").
- **The OCR queue file and the cloud lease marker are recognised in every spelling the
  filename fold joins.** A write of `/mokuro-reader/.MOKURO-QUEUE.JSON`,
  `.mokuro-queue.jſon` or one with a zero width space in it answers 405 for every
  account, as one of `.mokuro-queue.json` does, and a GET of any of them serves the
  generated queue document; before, a local library stored an uploader's file under
  such a name and then served it as the queue to every reader. Any request but a GET,
  HEAD, OPTIONS, PROPFIND or COPY from it of `.mokuro-bunko.json` in any spelling, and a
  COPY or MOVE onto it, answers 403 for every account on a local library too, as a
  cloud store refuses it.
- **Existing series get owners once, at startup.** A series folder whose volumes were
  all uploaded by one account, with no archive without a recorded uploader, becomes
  that account's. Every other folder (volumes from several accounts, archives copied
  in by hand, empty, and a folder listed at the root beside another spelling of its
  name, `Kingdom/` beside `kingdom/` or `Straße/` beside `STRASSE/`, whose uploaders
  are counted together and which is frozen anyway) has no owner and stays shared. Until this is done, an uploader's
  new files and folders are answered "try again shortly" (503); on a cloud library it
  is done once the first sync finishes (a library that is not connected holds nothing
  back and is done at a later start). A database upgraded from 0.7 records schema
  version 7.
- **When the server cannot tell who owns a series, it says "try again shortly".** If
  its database or the library listing fails while it checks a series owner or a
  volume's uploader, an uploader's request is answered 503 with `Retry-After`, also
  when that happens just before the file is written, instead of being let through or
  refused for good.
- **OCR generations can no longer be named `edit`, `curated`, `edit-<n>` or
  `curated-<n>`.** Those names are readers' corrections now (see "OCR corrections have
  their own layer names" below). A config that already names a generation one of them
  fails to load, with an error naming that row, until it is renamed.
- **0.8.0 needs its own OCR backend pack.** Packs of 0.7.x are not loaded. An
  automatic update downloads it with the binary. Otherwise the server, the processor or
  the Docker image installs it at the first start, before OCR uses the GPU: about
  350 MB for CUDA and about 3 GB for ROCm, plus about 20 MB for the Vulkan pack. With
  `MOKURO_OCR_AUTO_INSTALL=false`, run `mokuro-bunko install-ocr`. Backend packs are
  now tied to the release: 0.8.0's packs add nar-small, charspot-small and the
  AnimeText detector on a GPU and hayai-nova at patch budgets below 512, which no
  0.7.x pack has, so a pack that does not match what the release expects is not loaded
  and the release's own is installed in its place (the old one is removed). Until
  then a machine with automatic installs off reads only with ppocr-manga and the
  engines that run on ONNX Runtime on the CPU.

### Added
- **One first screen for the desktop app: "What is this Bunko for?"** A first run (and
  "Set up…" with nothing set up) opens on the setup wizard's own question, asked once:
  **Add OCR to my Mokuro Reader library**, **Host a library for readers** or **Use this
  computer as a processor**, with no header bar of pages that have nothing behind them.
  A library choice starts the library server with Bunko's default folder (asked for
  only when that cannot be written) and goes on in the wizard's next step, which does
  not ask the purpose again; the processor goes to the pairing page, and nothing is
  written or started for a library. With something set up, the same page shows what is
  set up and what can be added (a processor beside a library, a library beside a
  processor). The app's header lists only pages with something behind them. Replaces
  the two-card chooser (Library / Processor) and its folder question.
- **The desktop app shows its library server's setup and admin pages itself.** A
  library server the desktop app makes (a library choice on its first screen) has
  `admin: {in_app: true}` in its config. Its setup wizard and admin panel are served on
  the app's private control channel (`/app/library/` on the 127.0.0.1 control listener,
  signed in by the app with a single-use code, as its other pages), and the network
  port serves none of them. While it serves no readers, or no admin account with a
  password exists, it opens no network port at all. Whoever holds the control token
  (readable only by the user that runs Bunko) is its admin there, with no account. **Add
  OCR to my Mokuro Reader library** in the app makes no admin account, moves no listen
  address and needs no restart for a library on this disk. **Host a library for
  readers**, or **Let readers connect** later, asks for the admin password (the account
  `admin` when none exists), opens the network port in the same step (or refuses, and
  changes nothing, when the port is in use) and the admin page moves to the web, where
  that account signs in. Registration, Dynamic DNS and a tunnel are refused there until
  readers connect. The tray's **Open admin panel**, **Open library** and **Sign in
  again…** open these pages signed in; the control status names them (`urls.admin`).
  They show in Bunko's own window where it is installed (docs/rust-port/GUI.md §8):
  the tray hands such a page to the `mokuro-bunko-window` program beside it (its
  address on the program's standard input), and opens it in the system browser when
  there is none or it cannot show the page. A server set up elsewhere (Docker, a NAS, `serve` from a
  terminal) or hosting readers keeps its web pages.
- **Bunko's own window.** The desktop downloads have `mokuro-bunko-window` beside the
  program (inside `Mokuro Bunko.app` on macOS): the tray shows the app's pages (the
  first screen, the setup wizard, the admin panel, a processor's pages) in one
  window titled Mokuro Bunko instead of a browser tab; the first screen's step to the
  server it starts stays in that window. The window is reused (the next page from the tray
  goes to it and brings it to the front), keeps its size and position
  (`window.json` beside `tray.json`), and closes when the tray quits. Only the app's own
  pages load in it: a link to any other site, a cloud sign-in page included, opens in
  the system browser, and the setup wizard waits for that sign-in as before. It uses
  the system's web view: WebView2 on Windows, WebKit on macOS, WebKitGTK 4.1 on Linux
  (`libwebkit2gtk-4.1-0` on Debian and Ubuntu, `webkit2gtk4.1` on Fedora; the Linux
  build needs glibc 2.35, Ubuntu 22.04 or Debian 12 and newer). Where it cannot open
  (no WebView2 runtime, no WebKitGTK 4.1, no display) the page opens in the browser
  as before. The server, lite and Docker builds do not have it. On macOS the window
  has a Dock icon and a menu bar (Edit: copy and paste) while it is open.
- **Updates install Bunko's window with the program.** An in-app update installs or
  replaces `mokuro-bunko-window` beside the program (inside `Mokuro Bunko.app` on
  macOS, sealed with the bundle) when the new release's download has it, and removes
  it when the download has none, so an updated copy has the programs of a fresh
  install. A rollback puts back the window the copy had before. The tray starts the
  window only when its `--version` is the tray's own release; otherwise the page opens
  in the browser. A window open during an update keeps running until the tray restarts
  into the new release. A copy updated in place from 0.7 opens the app's pages in the
  browser until its next update: the 0.7 updater installs only the program.
- **A restart keeps the control listener's port and token**: `serve` leaves
  `<storage>/.control-resume.json` (0600) as it restarts (an update, a setup or library
  change) and the next start takes it, so a page the app has open stays signed in.
- **The setup wizard sets OCR up and installs it.** Its OCR step is a choice of
  preset: one line says what this computer reads with (the card found, or the CPU;
  another backend stays one click away), then a choice of how many OCR models to run.
  Setup suggests Essential when supported. Each preset lists its
  layers, the licences that are not Apache-2.0, and what it downloads here: the backend
  pack for this hardware once, then each model, with sizes. A preset this build cannot
  run is shown, cannot be picked, and says why; a memory warning shows only where this
  computer has less memory than a preset needs. Custom keeps the current layers for
  editing later under OCR. Choosing saves the layers as the admin panel's preset
  does and starts the install (`/setup/api/ocr`). The next step shows the install part
  by part: the backend pack (downloading, unpacking and checking each file), each model
  (downloading, with its size), then a check that opens every layer's engine once; each
  part names what it is doing and for how long, a part that fails says why and has a
  Retry, and setup can also finish while the install goes on. On the simple setup OCR on
  this computer is on; "another computer will read the OCR (a processor)" installs
  nothing, on either path. The last page follows the install until OCR is ready (or
  stopped, with a Retry), the first sync, the volumes waiting, the engine's first speed
  measurement and the first volume read, and says that new volumes are read by
  themselves. With `MOKURO_OCR_AUTO_INSTALL=false` the wizard's install still runs: it
  is asked for. A lite build keeps "Connect a processor".
- **An unfinished setup picks up where it stands.** What the setup is for (chosen on
  the desktop app's first screen, or on the wizard's first step) is kept by the server
  until setup ends (`<storage>/.setup-purpose`), so the tray's "Open admin panel", a
  reload or a new window never asks it again; a small "Change what this Bunko is for"
  link asks it again on purpose. The wizard opens at the first step still owed: past a
  library already connected, and at the OCR install while it runs (or once it ended).
  An install the wizard started and setup finished during goes on after the server's
  restart whatever `MOKURO_OCR_AUTO_INSTALL` says: it was asked for.
- **Start Bunko at login** is available on the desktop welcome screen. Setup
  preserves the existing preference until you change it.
- **Open OCR queue** and **Open library** are separate tray shortcuts for
  personal libraries. The queue is also accessible from setup and the
  library header. Hosted visibility and permissions stay unchanged.
- **`ocr.install_from` / `MOKURO_OCR_INSTALL_FROM`**: a folder every install without
  `--from` takes the backend pack from (the setup's, `install-ocr --if-needed`, the
  server's and a processor's background install), exactly as `install-ocr --from` does:
  the same checksums, the same warning when no signed `release.json` lies beside the
  archive, and model files found there under their release names before the network.
  Models missing from it download from their usual place. For a host that cannot
  reach the release, and for a build that is not published (no need for
  `MOKURO_OCR_AUTO_INSTALL=false` then).
- **Every install of the OCR backend ends with a check that the engines start**
  (`install-ocr`, the background install): each enabled generation's engine is opened
  once as this server's OCR opens it; one that does not start fails the install with
  its reason instead of failing at the first volume. The install's state
  (`status.install`, the admin panel, `/_admin/api/machine/install`) lists its parts.
- **A simple setup: OCR for a Mokuro Reader library.** The setup page's first step asks
  what this Bunko is for: **Add OCR to my Mokuro Reader library** (the default in a
  build with OCR on this machine), **Host a library for readers** (the full setup, as
  before) or **Use this computer as a processor** (before, a hidden choice of the
  library step). The simple setup asks where Mokuro Reader keeps the library (a
  folder, Google Drive, OneDrive, MEGA or a WebDAV server; not "This computer"),
  connects and checks it, then asks about OCR on this machine. It serves no readers
  and lets nobody register. In the desktop app it makes no admin account (see the
  entry above). On a server set up from its own web pages (`serve` from a terminal,
  Docker, a NAS), finished on the server's own computer it asks for no
  admin password: the server listens on this computer only from then on (`server.host`
  becomes `127.0.0.1`, or `::1` for a browser at `http://[::1]:…`; the server restarts
  at the end of setup), the account `admin` has no password, and the admin page opens
  on this computer without a sign-in. From another computer, or when `MOKURO_HOST`,
  `MOKURO_SERVER_HOST` or `serve --host` sets the listen address to one other
  computers reach, it asks for one admin password instead (the account `admin`) and
  says why; the listen address stays. The setup request names its purpose
  (`purpose: "simple"` or `"host"`), and the server checks the simple one (OCR on this
  machine, no readers, no remote access) and makes the admin without a password only
  for a request from this computer, naming it, unproxied, with readers off and the
  listener moving to this computer.
- **`MOKURO_ADMIN_PASSWORD` and `MOKURO_ADMIN_PASSWORD_FILE`**: the first admin's
  password for a container, the value itself (visible to `docker inspect`) or a file
  whose first line it is (a Docker secret). The setup page then asks for no admin
  password, and finishing it creates the account `admin` with that password (read
  then; never logged, shown or written to `config.yaml`). As with
  `MOKURO_SECRETS_KEY`, the value itself wins when both are set and a blank value
  counts as unset. A password shorter than 8 characters, an empty file, a file of more
  than one line or 4 KiB, or one that cannot be read stops the setup with the
  variable's name and the reason (a UTF-8 BOM and the line end are dropped, spaces
  kept). The server takes `MOKURO_ADMIN_PASSWORD` out of its environment at start, so
  nothing it starts inherits it.
- **The login page signs in the admin without a password by itself**, on the server's
  own computer, when a page sends it there (`?next=`): `GET /login/api/local` names that
  account only to a request that could sign in as it (answered `no-store`).
- **OCR presets** (`ocr.preset`): the admin panel's OCR section starts with ready-made
  sets of layers beside the hand-made list. The cards show how many Japanese text
  boxes have an exact reading in at least one layer and how long all passes took
  per page on reference hardware. Essential runs CharSpot and PP-OCR on both
  CPU and GPU. Comprehensive adds NAR-small and Hayai Nova. Everything adds
  Paddle with AnimeText. Custom keeps the current layers. Previously saved
  combinations still load with their original detectors.
  nar-small and charspot-small read with `animetext-blocks`. Choosing a preset shows
  the layers it adds, keeps, turns on again and turns off, and the downloads the new
  ones need, before Apply. A row that already reads as a layer keeps its id and name,
  and a row outside the preset is turned off. A change of primary requires
  confirmation in the admin panel. Cards
  name each layer's licence when it is not Apache-2.0, and a preset whose models no
  machine of the library runs (no `gpl-models` or `nc-models` build) cannot be picked.
  Without the wizard, a fresh install is `default`; a config with a hand-made list is `custom`. `POST
  /_admin/api/ocr/generations/preset` (`dry_run`, `confirm_primary`) applies one, and
  `mokuro-bunko config set ocr.preset <name>` does from the command line.
- **A preset's layers run fastest first, by measured speed.** Each layer's rate is its
  benchmark on each machine (else its recent volumes' real rate), added up over the
  machines that measured it; layers not measured yet follow in the order hayai-nova,
  ppocr-manga, charspot-small, nar-small, paddle-manga, and the primary stays first.
  The server re-sorts within 20 s of new results while a preset is active. Only the
  order changes: no layer is renamed, the primary stays, nothing is read again. A
  slow layer runs last.
- **Rates say how much a day they come to.** Each layer shows its rate in pages a
  minute with about how many volumes a day that is (200-page volumes, read around the
  clock), and whose rate it is (this computer, a processor, or the machines combined);
  before a result, "not measured yet".
- **Memory warnings.** A preset card, the preview and a layer say when a machine
  reports less memory than an engine needs ("paddle-manga needs about 6 GB of memory;
  this computer has 4 GB"), its card's memory where it runs on a card. Processors
  report the machine's memory and the card's (`host.memory_mb`, `host.gpu_memory_mb`).
  A warning never blocks a preset.
- **Everything** (`handwriting`) adds Paddle with AnimeText
  to the four-model set. The earlier `everything` preset keeps Paddle with PP-OCR.
  Paddle and NAR estimate line breaks from whitespace in AnimeText blocks.
  When the spacing is unclear, Reader may reflow the text.
- **Recipes for Add generation.** The Custom editor's Add generation offers Balanced
  (hayai-nova on `ppocr-manga`), Japanese text blocks (nar-small on `animetext-blocks`),
  Fast on CPU (charspot-small on `animetext-blocks`), Lightest (ppocr-manga),
  Handwriting (paddle-manga on `animetext-blocks`), Display
  text and sound effects (paddle-manga on `ppocr-manga`), and an empty row, each with
  what it is for and its licence.
- **A running benchmark says where it is.** The bench answer carries `phase`
  (`queued`, `sampling`, `loading`, `measuring`, then its end state), `phase_seconds`,
  `elapsed_seconds`, `quiet_seconds` and `progress.rate_text`; the panel shows the
  phase in words with its time (getting the model ready: downloading it if needed,
  loading it, warm-up pages, with a note that a card's first run can take several
  minutes), then the trial, its pages and the rate so far. Cancel works in every
  phase.
- **Turning readers on asks a passwordless admin for a password first.** On a server
  run outside the desktop app and set up to listen on this computer only, without an
  admin password, **Let readers connect** (admin panel, Library) opens a short form: the password and its
  confirmation (8 to 128 characters). `PUT /_admin/api/storage/readers` sets it and
  turns readers on in one request (`admin_password`), and refuses with 409
  `password_required` while the admin has none; the page then signs in again with the
  new password, since a new password ends the account's sessions. On a server whose
  `server.host` is a loopback address the form also says that readers on other devices
  need `server.host: 0.0.0.0` (or `MOKURO_HOST`) and a restart: the switch does not
  change where the server listens. In the desktop app, where there is no admin
  account, the same form makes the account `admin` and opens the network port (see
  above).
- **Keep the library in a folder you choose** (`storage.library.backend: folder`,
  `storage.library.path`, `MOKURO_LIBRARY_PATH`): the same folder Mokuro Reader's
  Local Folder uses, on this computer, a second disk or a mounted share. Bunko treats
  it like a cloud folder (queue file, marker, OCR results written in place) and
  watches it, so changes the reader makes show within seconds. It is distinct from
  This computer (Bunko's own `library` folder); switching between them, or to another
  folder, leaves the old library where it is. Bunko's removals go to a hidden
  `.mokuro-bunko-trash` folder inside the library, kept 30 days. The setup wizard and
  the admin panel's Library tab offer **Local folder**, with **Browse…** for a browser
  on the server's own machine (`/setup/api/fs`, `/_admin/api/fs`, which refuse any
  other caller, a request a proxy forwarded or a page naming another host included);
  elsewhere the path is typed. A browser on another computer may connect a folder
  only at or under `storage.library.folder_roots` (`MOKURO_LIBRARY_FOLDER_ROOTS`),
  which only the config file or the environment sets and is empty by default; the
  refusal says how to allow it. Nobody may choose the top of the system disk, a
  system folder, Bunko's own folder or settings folder, or a folder holding one;
  the setup and admin pages never take a Windows network share or device path
  (`\\server\share`, `\\?\…`), which only the config, the environment and the CLI
  may name. A browser elsewhere is told the same for any folder it cannot use, so
  the Check tells it nothing about the server's disk. Inside the library, symbolic
  links and junctions are neither listed, watched nor followed: no read, write, move,
  trash or delete goes through a linked folder, wherever it sits on the path.
- **`mokuro-bunko library connect folder --path DIR [--create]`** connects a library
  folder from a terminal.
- **OCR can take work volume by volume.** With `ocr.queue_order: volume` (Admin → OCR →
  Queue order) each volume runs on one machine, its jobs back to back from one download
  of its archive, and volumes start in the order their first job would come by
  generation (with several machines or lanes, several volumes run at once, one per
  lane). While that machine is connected and able to run the volume's next job, no other
  machine is offered it; a job it cannot run (an engine it does not have) goes to
  another machine, which downloads the archive itself and runs every other job of the
  volume the first one cannot. This server's own OCR on a
  cloud library keeps the spooled archive pinned for the whole volume, and a processor of
  this release keeps its copy between the volume's jobs when the library asks it to
  (older processors download it for each job). Only a job that finished keeps its copy,
  and the copy goes once the library no longer runs the volume there (every job it
  sends says which it does, none by generation), when the connection ends, or after 6
  hours with no job of the volume; the result of a copy of an archive replaced outside
  WebDAV since the job was sent is discarded, and the job goes back to the queue. A
  volume waits for its machine through that machine's benchmark or hold. On a MEGA
  library this is the default, because its transfer quota counts every download;
  elsewhere the queue still runs generation by generation unless set. The cost is
  throughput: a machine loads each generation's models again for every volume and takes
  no volume ahead. The queue page, the reader's queue file and the ETAs follow the
  order.
- **Sidecars and the queue file name the OCR's parts with versions.** A sidecar Bunko
  writes now carries `ocr_engine.parts`, e.g. `[{"role": "recognizer", "name":
  "Hayai Nova", "version": "2.5"}, {"role": "detector", "name": "PP-OCR Manga",
  "version": "0.3"}]`: the recognizer, then the line or block detector, or one part
  when the engine is its own detector. Each job in `.mokuro-queue.json` carries the same
  list. Readers label OCR layers and pending jobs by it ("Hayai Nova 2.5 · PP-OCR Manga
  0.3") instead of the file's mokuro version or a generic name.
- **Two more OCR engines: `charspot-small` and `nar-small`.**
  [manga-ocr-charspot-small](https://huggingface.co/muscgab/manga-ocr-charspot-small)
  finds and classifies every character and has no decoder;
  [manga-ocr-nar-small](https://huggingface.co/muscgab/manga-ocr-nar-small) (the model
  of its `r16` branch) writes a text of up to 160 characters in one pass. On the CPU
  both run on ONNX Runtime and need no backend pack (both also read on a GPU, see
  below), and both read a whole text block at once rather than a line: the layout's blocks on a
  line detector, the detector's own boxes on `animetext-blocks`. Their text stands as
  read; PP-OCR's read is used only where they read nothing. On a 16-core desktop CPU a
  12-page sample ran at 2.1 pages a second with `charspot-small` and 1.2 with
  `nar-small`, where hayai-nova reads 0.4. Japanese only. Their weights are
  CC BY-NC-SA 4.0 (non-commercial); they are fetched from the author's repository at a
  pinned revision when a generation first uses them. The author publishes nar-small's
  `r16` model without an ONNX file: Bunko runs it with a 0.7 MB graph of its own that
  holds no weights (from the pre-release `textbox-graphs-v1`; `tools/textbox_export`)
  over the author's own `model.safetensors`.
  On all 7,789 boxes of JMangaBench_Read v1.3.3 (Composite, 1 − NED over printed and
  non-printed boxes / boxes read exactly), through this pipeline with each box on a page
  of its own: `nar-small` 95.84 / 90.6% on the default detector and 96.73 / 92.1% on
  `animetext-blocks`, `charspot-small` 93.72 / 86.0% and 95.08 / 88.0%, against
  hayai-nova's 94.58 / 86.2% (docs/rust-port/MODELS.md §8).
- **`nar-small` reads on an NVIDIA or AMD GPU** with the libtorch backend pack (at fp16
  by default, see below; at fp32 with the same ids as on the CPU); elsewhere it reads on
  the CPU as before. On a card it
  reads all of a page's blocks in one call (in batches of up to 64, 8 on a card with
  less than 4 GB), from a compiled graph of ours with no weights in it (the pre-release
  `textbox-torch-v1`, about 4 MB per card type) bound to the same `model.safetensors`
  of the author that the CPU route reads. A card the release has no package for, a
  development backend pack without text-box reading, or a failed load leaves the row on the CPU,
  with the reason in the log. `pools.stage_device.engine` may now name a card for a
  `nar-small` row, and the benchmark tries its engine stage on the CPU too and keeps
  the faster. The sidecar's `ocr_engine.weights` names the export set it was read with
  (`textbox-torch-v1` on a card, `textbox-graphs-v1` on the CPU).
- **nar-small reads at fp16 on a GPU in every auto mode**, the default `auto-accuracy`
  included (`fp32` keeps full precision): on JMangaBench_Read fp16 scores the same as
  fp32 (composite 96.16 vs 96.15), on two test volumes its text equals fp32's on all
  752 lines, and on an RX 9070 XT the model reads about 17x faster (1,421 against 83
  crops/s at batch 32; 16.3 against 7.3 pages/s end to end on `animetext-blocks`,
  whose detection then sets the pace). The CPU reads at fp32. Sidecars record the
  precision; nothing is re-read. The fp16 package is the author's own fp16 mode bound to the same fp32 `model.safetensors`, cast to
  fp16 on the card as it loads; no fp16 copy of the weights is made or hosted. A card
  whose fp16 package did not pass Bunko's fp16 check (at most 0.1% of JMangaBench_Read's
  crops read differently from fp32, and no paired loss) has none and reads at fp32.
  `nar-small` rows offer `auto-accuracy`, `auto-balanced`, `auto-speed`, `fp32` and
  `fp16`; a row with `precision: bf16` is refused (`nar-small has no bf16; use fp16 or
  an auto mode`), and a forced `fp16` row is never given to a machine without a card
  that runs it.
- **Text-box crops round each edge to the nearest pixel** instead of widening it
  outward, so a block detected on a GPU and on the CPU is cut the same way (a box
  edge of 53.0 against 53.000015 no longer becomes a 1 px wider crop). It applies to
  `nar-small` and `charspot-small` blocks; line-reading engines such as `hayai-nova`
  are unchanged. On JMangaBench_Read the change is noise: nar-small on
  `animetext-blocks` 96.73 → 96.71 (95% CI −0.13 to +0.09), on the default detector
  95.84 → 95.79 (CI −0.11 to +0.01). Volumes already read are not re-read.
- **`charspot-small` reads on an NVIDIA or AMD GPU** too, with the libtorch backend
  pack (fp32: the same characters, the same reading order and boxes within half a
  pixel of the CPU's); elsewhere it reads on the CPU as before. On a card two compiled
  graphs of ours with no weights in them (in the same `textbox-torch-v1` pre-release)
  find the characters and read them, bound to the authors' own `model.safetensors`
  (44 MB, fetched from their repository at the pinned revision; the CPU route reads
  their ONNX file instead, which a card does not fetch), and the step between the two
  graphs and the reading order run on the host. All of a page's blocks are read in one
  call (at most 64 at a time, 8 on a card with less than 4 GB). A block with more than
  1,024 characters is read on the CPU, with a line in the log. As for `nar-small`, a
  card with no package, a development backend pack without it, a failed load, or a machine that cannot
  download the safetensors (`MOKURO_MODELS_DOWNLOAD` off) leaves the row on the CPU;
  `pools.stage_device.engine` may name a card for a `charspot-small` row, and the
  benchmark tries its engine stage on the CPU too. The sidecar names
  `textbox-torch-v1` as its export set when it was read on a card.
- **Two more detectors: `ctd-lines` and `animetext-blocks`** (weights GPL-3.0).
  `ctd-lines` is the line map of
  [comic-text-detector](https://github.com/dmMaze/comic-text-detector): it boxes
  dialogue tightly and leaves most sound effects and furigana out, and its lines are
  read, merged, laid out and ordered exactly like the default detector's.
  `animetext-blocks` is [AnimeText YOLO12-x](https://huggingface.co/deepghs/AnimeText_yolo),
  a block detector: it boxes whole pieces of text, for the engines that read blocks
  (`charspot-small`, `nar-small`, `paddle-manga`). A generation that pairs it with another engine is
  refused with the reason. Its repository is gated, so its file is fetched from this
  project's `upstream-models-v1` release. Neither is the `ctd` or `animetext` detector
  of 0.5: a row that still names one of those keeps reading with `ppocr-manga`.
- **The AnimeText block detector runs on an NVIDIA or AMD GPU** with the libtorch
  backend pack, with the same blocks as on the CPU (in testing about 22 pages/s on an
  RX 9070 XT, 2.4x the CPU pool of a 16-core desktop, which leaves those cores to a
  CPU engine pool). It runs at fp32 from a compiled graph with no weights in it (the
  pre-release `detector-torch-v1`, one package per card type; AGPL-3.0, since it is
  compiled Ultralytics code) bound to the same `animetext_yolo12x.onnx` the CPU route
  reads; the suppression of overlapping boxes stays on the host, one code for both
  routes. Its `detect` stage follows the engine's card, else goes to the first card
  that has a package for it; a card with less than 4 GB of memory, a card the release
  has no package for, a development backend pack without the detector, `ocr.backend: cpu`, or a
  failed load keeps it on the CPU, with the reason in the log.
  `pools.stage_device.detect` may now name a card for a row on `animetext-blocks` (the
  line detectors stay CPU only), the planner sizes a detect stage on a card, and the
  benchmark tries it on the CPU too and keeps the faster. The sidecar's
  `ocr_engine.weights` names `detector-torch-v1` first in its export set when the
  blocks were detected on a card. Only builds with GPL models (`gpl-models`) have it.
- **Model licences are shown, and restricted ones can be built out.** The admin panel
  shows the licence beside an engine or detector whose weights are not Apache-2.0, and
  the catalog API carries `license` and `license_class` for each. The models above are
  opt-in and in the release builds; `xtask dist --permissive-models` (a build without
  the `gpl-models` and `nc-models` Cargo features) makes a program that neither
  offers, downloads nor runs them. The code that runs them is this project's own.
- **Server analytics for the admin: what is downloaded and read, by whom, and what
  it costs.** A new counting layer sees every request, WebDAV (any method: PROPFIND,
  GET, PUT, MOVE, LOCK, ...) as much as the web pages and JSON APIs, and keeps, per
  hour and per day, the requests and response and request body bytes by protocol,
  method, category (volumes, OCR sidecars, covers, navigation and metadata, progress
  and profile sync, uploads, ...) and status, latency histograms, errors, failed
  sign-ins per IP and username (WebDAV Basic auth and the login page alike), the
  slowest requests, 304 and gzip savings, aborted and resumed downloads, and who
  downloaded which volume. Accounts are counted by name, OCR processors as bandwidth
  only, anonymous visitors by a salted pseudonymous id (per IPv4 address or IPv6
  `/64`, its salt replaced every IP retention period; past 10,000 a day the rest count
  together); raw client IPs are kept only `analytics.retention.ip_days` (30). A
  download counts once most of the file was sent, and `//` or `/./` in a path never
  splits one. It costs no I/O on the request path: counters
  live in memory and are written every `analytics.flush_seconds` (60) to their own
  `analytics.sqlite` beside `mokuro.db`, rolled into daily totals hourly and pruned by
  retention. Memory is bounded even when every request comes from a new address: what
  a window keeps per client (its address, anonymous id, origin, a refused username cut
  to 64 characters) shares a 10 MiB budget, origins stop at 500 a day (the rest count
  as `(other)`), and what does not fit is counted as dropped. Every view is served
  under `/_admin/api/analytics/` (`overview`, `traffic`, `principals`, `series`,
  `funnel`, `reading`, `users`, `library`, `health`, `host`, `crawlers`, `clients`,
  `geo`), and the new `analytics:` config section is editable at
  `PUT /_admin/api/settings/analytics` and through `MOKURO_ANALYTICS_*`.
  `analytics.enabled: false` passes requests through untouched and writes nothing
  (no library scan, no geography download either). The main database gains an index
  on `volume_identities(volume_uuid)`.
- **A "Popular" order in the public catalog.** The catalog's sort menu ranks series by
  whole downloads over the last 30 days (accounts and anonymous visitors, a repeat on
  another day counting again, OCR processors never). `/catalog/api/library` gives each
  ranked series a `popular_rank` (1 = the most downloaded) and nothing more: no count
  leaves the server. The ranking is kept in memory and refreshed in the background, so
  the catalog never reads the analytics database. With analytics off there are no
  ranks and the option is not offered.
- **An Analytics tab in the admin panel.** Overview, Traffic (by category, protocol,
  method or detail, WebDAV by method, the bytes progress and profile sync and
  navigation cost), Popular (most downloaded and read series, against the previous
  period, with each series' completion funnel), Reading, Users, Library, Clients &
  geography, Health, Server, Crawlers and Settings, over 24 hours to all time. The
  charts are plain inline SVG with a hover and keyboard readout and a table view
  under each; it works at phone width. In the bandwidth-by-visitor lists (Users,
  and the Overview's "Most bandwidth") anonymous visitors are one row, "Anonymous
  visitors · N visitors", ranked by their summed bytes among the accounts, so many of
  them never push an account off the list; it opens to each visitor with their IPs
  (`principals?anon=group|split|only`). Every visitor count, the client mix, crawl
  detection, geography and the failed sign-ins per IP stay per visitor.
- **Analytics: reading, active accounts and the completion funnel.** The files Mokuro
  Reader syncs over WebDAV (any client writing them counts the same) are read back
  about ten seconds after they are written: `positions.json` for who opened which
  volume when, the reading history (`history/<device>/*.events`, decoded with the
  reader's own segment format) for pages and time read, `volume-data.json` for
  progress, finished volumes and device names. Re-uploads, other devices' merged
  copies, a volume listed twice in one file and the reader's DELETE-then-PUT never
  count twice. Reading shows minutes, pages and readers per day and the top readers
  and volumes; Users the accounts active per day, week and month, and each account's
  traffic, reading time, finished volumes, devices and apps; the funnel, per volume of
  a series in library order, who downloaded, started and finished it, and how far
  reads got (a quarter, half, three quarters).
- **Analytics: file types, page formats, growth, uploads and dormant series.** A
  background scan (2 minutes after start, every `analytics.library_scan.interval_hours`,
  and on **Rescan now**, `POST /_admin/api/analytics/library/rescan`) counts the
  library's files by kind (archives, OCR sidecars and layers, covers, `series.json`,
  ...) and extension, the archive types per series and the series without any sidecar,
  and keeps one growth snapshot a day. It lists folders and reads sizes only, so a
  cloud library is counted from its store's index without a download. On a library on
  this disk it also counts the page image formats inside each archive (JPEG, PNG,
  WebP, AVIF, GIF, JPEG XL) from the zip directory alone, at most 20 archives a second,
  each read again only when it changes; zip64 archives and self-extractors are read
  too. Uploads per day per uploader come from the counted WebDAV uploads, and from the
  main database's upload records for the days before analytics; a series with no
  download and no read in 90 days is listed as dormant. Case and spelling variants of
  a series folder are one series.
- **Analytics: server readings and crawl detection.** The Server view charts the
  process's memory (RSS and peak), CPU, open connections and requests in flight, per
  minute for a day and per hour beyond, sampled every 15 s on Linux, Android, Windows
  and macOS (Docker and musl included; in a container the cgroup memory limit is the
  host memory shown); a time the server was down is a gap, not a zero. The Crawlers
  view lists episodes of one IP touching at least `analytics.crawl.min_series` series
  that are also `min_coverage` of the catalog within `window_hours`, over WebDAV or
  HTTP: volume downloads (`download`), per-series folder listings and catalog pages
  (`metadata`), or both (`mixed`), with the principals, client, country, volumes, bytes
  and requests of each, and how often each IP did it. Mokuro Reader's normal sync (its
  one depth-infinity listing, the `series.json` files it refreshes, covers, a few
  downloads) never opens one. Reported only: nothing is blocked or slowed.
- **Analytics: client mix and rough geography.** Each request is classified by
  `Origin` and `User-Agent` (hand-rolled, no UA database): the hosted Mokuro Reader
  (its configured origin), a reader on another origin, Bunko's own pages (its own
  origin decided as the CSRF check decides it), WebDAV clients (rclone, davfs2, the
  Windows mini-redirector, Finder, Cyberduck, GNOME Files, Kodi, Nextcloud, WinSCP), API
  tools (curl, wget, Python, Go, Node.js) and crawler bots, with the browser and OS
  family; requests, bytes and distinct visitors are broken down by app, client,
  browser, OS and protocol, the WebDAV clients on their own, with the cross-origin
  `Origin`s. The opt-in `analytics.geo` downloads DB-IP's free country database
  (CC BY 4.0) on demand, falls back to last month's while this month's is not out,
  caps it at 64 MiB, verifies it before it replaces the stored one, refreshes it
  monthly and on **Refresh database**, and answers lookups in memory (`LAN` for local
  addresses) for WebDAV and web requests alike. New dependency: `maxminddb` (ISC).
- **`/login/api/me` says where an account may add files** (`permissions.addFiles`):
  anywhere (`all`), everywhere but the `closedSeries` other accounts own (`open`, an
  uploader), or nowhere (`none`). A reader can tell from it that the server enforces
  series owners. `metadata.ownedSeries` now lists the series the account owns. When
  the server cannot read who owns what, these lists err towards closed: a series it
  is unsure of is reported closed and not owned.
- **`/login/api/me` lists the volumes an uploader may publish corrections for in a
  shared series** (`permissions.curated.volumes`, with `curated.scope` `owned`): each
  `{series, volume}` (the series folder, the archive name without `.cbz`) of the
  volumes it uploaded in series it does not own, so a reader can offer Publish volume
  by volume there, not only for whole series it owns. A series another account owns
  is listed only where the volume's curated layer exists already. Bunko still decides
  each publish.
- **Set a library up in Google Drive, OneDrive, MEGA or a WebDAV server.** The setup
  wizard asks where the library lives, then connects it with one button: a browser on
  the server signs in directly. Anywhere else (Docker, a NAS, a phone), Google Drive
  gives a code to enter on any device, shown in the wizard, the admin panel, the tray
  and the log; OneDrive gives its sign-in page to open on any device, then you paste
  back the address the browser ends on (`http://localhost:…/bunko?code=…`), since personal
  Microsoft accounts cannot sign in with a code (a code stays available for work or
  school accounts, and a code refused for a personal account says to use the browser
  instead). The
  Check step counts the volumes Bunko can see; on Google Drive it asks which Mokuro
  Reader you use and offers the other one when few volumes are visible. Readers can
  keep reading straight from the cloud (the default for a cloud library), or connect to
  Bunko as before. The admin panel's new **Storage** tab shows the library's health,
  first sync, uploads, conflicts, lease and quota, and connects, signs in again,
  changes the Drive pairing or disconnects (waiting for, exporting or discarding what
  is not uploaded yet; nothing in the cloud is deleted). An export from the admin panel
  goes to a new folder under Bunko's storage folder (`exports/`), named in the reply;
  `library disconnect --export DIR` copies it into a new or empty folder of your own.
  The same from a terminal or
  `docker exec`: `mokuro-bunko library connect gdrive|onedrive|mega|webdav` and
  `library disconnect`. `library connect` opens the sign-in page in the browser in a
  desktop session, and otherwise prints a code (Google Drive) or the sign-in address
  and asks for the address the browser ends on (OneDrive; `docker exec -it`);
  `--browser`, `--device` and `--paste` choose instead; `doctor` checks the pairing, the spool and the credentials
  file. The tray shows one library line ("Google Drive · synced 1 min ago") and
  "Sign in again…" when needed.
- **Folders and volumes whose names differ only in case are joined in a cloud
  library.** Google Drive, MEGA and many WebDAV servers can hold `Kingdom/` beside
  `kingdom/`; Bunko now moves the younger spelling's volumes into the oldest one by
  itself, once neither has changed for a while and no OCR runs on them, and puts the
  emptied folder in the provider's trash (never a permanent delete). A copy that is
  byte-for-byte the same goes to the trash; covers, layers and OCR files only the
  younger folder has move in under the older spelling; its `series.json` is merged into
  the series first. When both spellings hold different OCR for the same archive, the
  one matching the primary OCR setting becomes the main file and no copy of the other
  is kept beside it: the younger folder's goes to the provider's trash, and the older
  folder's is written over in place (a provider that keeps old versions keeps it).
  Two different archives (or OCR files Bunko cannot choose between)
  stay where they are, listed under the Library tab's conflicts with **Keep this copy**
  / **Keep that copy**; the tab also lists the **Recent merges**. Upload owners, OCR
  records and volume ids follow every moved volume. A folder Mokuro Reader keeps
  recreating is left alone after the fourth merge in a day.
- **positions.json and reading history per account, and `/login/api/me`'s `version`,**
  came early in 0.7.8 (see there). 0.8 carries them to cloud libraries (next entry) and
  reserves the per-user names in any spelling (see Breaking).
- **Per-account files on a cloud library's folder.** The account named as the readers'
  progress account (Library tab) now really shares its files with a reader that reads
  the cloud folder directly: its volume-data, profiles, goals, positions and reading
  history are the cloud folder's own, as the 0.8 design intended; every other account
  keeps its own files on this server. A change of that account in the admin panel
  applies at once. The cloud folder's `.mokuro-bunko.json` lists the per-account files
  (`per_user_files`), so a reader reading the cloud directly can sync its reading
  history there too.
- **`/login/api/me` says where a reader's OCR corrections go.** It lists
  `per_user_layers: ["edit"]` (each account keeps its own `edit` layer, so a reader
  may push it) and `permissions.curated.scope`: `all` (editors, inviters, admins),
  `owned` (an uploader, on the volumes it uploaded and every volume of a series it
  owns) or `none`, for publishing the shared `curated` layer. A cloud folder's
  `.mokuro-bunko.json` says `curated: true`.
- **Internal: an interop rig that runs every party as its own process.**
  `cargo xtask interop rig cloud --provider google|microsoft|mega|rclone|all` starts a
  testing build of the server on cloudsim (or on rclone's WebDAV server, a pinned
  release checked against its sha256) and checks a cold start, the first adoption of a
  reader's `series.json`, uploads through provider faults, OCR results from the fake
  processor, the lease handed to a second server, and the hold on a full provider; the
  results and every party's log go to `target/interop/rig/`. A testing build reads its
  store's lease and retry timing from `MOKURO_TEST_CLOUD_TUNE` (refused, like the other
  test variables, by a build without the hooks). cloudsim now stamps writes on the wall
  clock its `Date` header shows (a lease marker never looked fresh before),
  `/_sim/mega/account` answers the account's saved session, and `DELETE
  /_sim/violations` answers the violations it cleared.
  The browser suites (`dav`, `api`, `bridge`, `direct`, `shared`) build Mokuro Reader
  with `--mode interop` (from `--reader-dir`, or the commit `interop/reader.ref` pins),
  serve it, start the parties each suite needs and run its Playwright specs from
  `interop/e2e/rig/<suite>/`, offline (every request off the machine is refused and
  fails the spec that made it, and the browser resolves no host but the loopback ones).
  A spec that needs a reader capability the reader lacks fails, unless
  `interop/pending-reader-caps.txt` lists it; `--rclone-bin` uses an installed rclone
  of the pinned release. A spec can restart, stop and start the suite's server through
  the runner's control port (`RIG_CONTROL_URL`), to meet a lease claim, a resume or a
  holder gone. cloudsim answers a file's stored bytes (`GET /_sim/content`), keeps a
  MEGA session per sign-in, and takes the thumbnail attribute megajs puts on an upload.
  Scenarios: a first connect as every role judges read-only and reads Allow as `/me`
  says (S7), a cleared spine offset leaves `series.json` without one and is not
  re-sent (S8), each account's edit layer is its own while the curated layer is
  published once for all and both follow a volume's rename and delete (S2), and each
  account's reading history and `positions.json` stay its own, on Bunko's disk or a
  cloud reader's folder alike, out of the catalog, `series.json` and the queue (S3),
  renamed volumes and series keep the provenance Bunko sealed (an edited volume its
  `edited` marker) and are not queued again (S4), and a volume renamed while its OCR
  runs gets its sidecar under the new name, never a numbered one (S6). Duplicate
  `mokuro-reader` folders (two at the top, an older one inside another folder that is
  read but never merged) end in the oldest top-level one: merged by Bunko alone under
  its lease, its marker following, with no Suspect, also while the reader syncs (S1),
  and by the reader alone, with no Bunko and with Bunko stopped, which then restarts
  with no hold (S9). cloudsim's `/_sim/tree` marks a node that went to the trash itself
  `explicitly_trashed`. processor-fake
  takes `--page-text` (every page one text block), and a testing build's
  `/queue/api/status` tells the admin how many library walks have finished (`walks`).
- **Internal: nightly test builds for Mokuro Reader's CI.** Every push to `main` or
  `0.8/remote-storage`, and every night, publishes a testing server and cloudsim for
  Linux x86_64 as the pre-release `nightly` or `nightly-0.8`, replaced each time. They
  are test builds, never offered as an update.

### Changed
- **Automatic updates are on by default.** `update.auto` (the library server) and
  `processor.auto_update` (a processor) were off unless set; they now read as on for a
  config that does not mention them, so an install upgraded from 0.7 that never set
  the option updates itself from now on: when a newer release is out and nothing is
  running (the running volume or upload finishes first), it installs the release and
  restarts, and it never downgrades. A config that sets either key keeps what it
  says, and so does one that sets `update.check: false` and says nothing about
  `update.auto` (it stays off). Only an install that can replace itself acts on it (a
  tarball, `install.sh` as a user, the Windows zip, the macOS app); a Docker image or a
  package-managed install ignores it and is updated by pulling the image or through the
  package manager. To keep it off: untick **Install updates automatically** in the
  admin panel's Updates card, or set `update.auto: false` (`mokuro-bunko config set
  update.auto false`); on a processor, `processor.auto_update: false` in
  `processor.yaml`, its Settings → Updates page, or `processor setup
  --no-auto-update`. The processor's pairing page starts with the box ticked, and
  `processor setup` asks with Yes as the default (`--auto-update` is still accepted).
- **Choosing the library folder: one field that says what is in the folder.** The
  setup wizard's Local folder step and the admin panel's "Use another library…" share
  one control. In Bunko's window, **Choose folder…** opens the system's own folder
  dialog (GTK's on Linux, the Windows and macOS dialogs through rfd), at the folder the
  field names; in a browser on the computer that runs Bunko it opens a folder sheet
  over the page (the path bar, Up, the subfolders, one **Choose** button); a browser on
  another computer types the path and is told up front which folders it may use. As
  soon as a folder is chosen or typed, the field says what Bunko finds there: "A Mokuro
  Reader library: 34 series, 412 volumes", an empty folder (a new library starts
  there), files but no volumes, a folder not made yet, a folder Bunko cannot write,
  the library one folder down ("The library is in the folder “mokuro-reader” inside
  this one", with a button to use it) or why the folder cannot be used, each with what
  happens next. A folder that holds a library shows its counts in the sheet, not its
  series folders as things to pick. The step's one button is **Next**: it connects
  the folder (making it when it is not there yet) and goes on, with no separate Check
  step. On this computer the field also offers a library it finds in a few fixed
  folders of the home folder (`Documents/Mokuro-Reader`, `Mokuro-Reader`,
  `mokuro-reader`, `Mokuro Reader`, and the same under `Documents`), only reading them.
  The wording of a "full path as this server sees it" is gone. On "Add OCR to my
  Mokuro Reader library" a folder Bunko cannot write is refused (the field says so and
  the server refuses the connect: no OCR text could be saved there); hosting still
  takes a read-only library, with a warning.
- **A cloud library is Bunko's as soon as it starts looking after it.** Bunko no
  longer waits about 10 minutes before its first claim on a cloud library (or the
  first after a long stop): it writes its marker and holds the library at once, so
  uploads, moves and OCR results go through from the start. Only another Bunko's
  marker that is still live keeps it out. The Storage page then asks: **Another Bunko
  is using this library**, "laptop" last checked in 3 min ago, with **Use this
  computer instead** and **Leave it to laptop**; when the other one may be an earlier
  install on this computer, or this Bunko's own earlier run restored from a backup,
  it says when to choose this computer. "Leave it" is remembered; this Bunko still
  takes the library by itself once the other one quits or stops checking in. A Bunko
  whose library was taken over says so and never takes it back by itself. A marker
  this computer's other store folder for the same library wrote (another Google
  pairing, another folder path), from a run that folder recorded and under this
  computer's name, is not "another Bunko"; a copy of the data folder on another
  computer is. The tray says "{name} is using it", and a server without a screen logs
  one line saying how to take over.
- **Quit hands a cloud library over.** The tray's Quit writes `released` into the
  library's marker (waiting at most 5 s), so another Bunko takes the library at once
  instead of after its marker runs out. A restart for an update, and a stop by a
  signal (`docker stop`, Ctrl+C), still write nothing. Before `released` is written,
  Bunko stops starting writes and lets the one in flight finish, also on Disconnect.
- **An admin without a password signs in only while the server is closed to
  others**: the socket it is bound to is a loopback address (not only `server.host`,
  which a setup may change for the next start), readers are not served, registration
  is disabled, Dynamic DNS is off and no Cloudflare tunnel runs. A start that finds it
  open revokes that account's tokens, and it gets a web token only (`kind: reader` or
  `processor` without a password is refused). The setup makes such an account only
  under the same rule, so `MOKURO_SERVE_READERS` set to true, or
  `MOKURO_REGISTRATION_MODE` other than `disabled`, makes the setup ask for a password.
- **A token of an admin without a password works only while Bunko is closed to
  others, checked on every request**: readers, registration, Dynamic DNS, a tunnel or
  another listen address turned on while Bunko runs refuse it at once (before, only
  the next start revoked it). The admin panel refuses that admin what would open Bunko
  (registration, Dynamic DNS, a tunnel, readers: 409 `password_required`, "set a
  password first"), and when an admin with a password does it, that account's
  sign-ins end at that moment.
- **"This computer" takes this server's exact own origin**: the passwordless sign-in,
  the setup without a code and the folder browser compare an `Origin` with the
  request's scheme, host and port exactly (a default port written or not alike; a
  `Host` without a port is the default port, not any port), with or without
  `Sec-Fetch-Site`. Another port of the same name, such as a dev server on
  `localhost:5173`, or the other scheme, is another origin.
- **"This computer" means a request with no page of another origin behind it.** The
  passwordless sign-in, the setup without a code and the folder browser refuse a
  request whose `Origin` is not this server's own or whose `Sec-Fetch-Site` is not
  `same-origin` or `none` (a page on another local origin, such as a dev server, could
  otherwise act as this computer), one with no `Host`, and one carrying
  `X-Forwarded-Proto`, `CF-Connecting-IP`, `True-Client-IP` or `Via` as well as the
  forwarding headers checked before.
- **`POST /login/api/token` reads JSON only**: a body of another type answers 415.
- **A setup whose config cannot be saved while it moves the listen address fails**
  (500), creates no admin and leaves setup open; before, the admin without a password
  was made and could never sign in.
- **Every rate in the admin panel is pages a minute**, slow or fast, with enough
  decimals that a slow one never reads as 0 (`0.4 pages/min`): the benchmark's live
  rate, its trials and result, a precision pick's comparison, and the pools notes, which
  said pages a second or seconds per page.
- **The admin panel's OCR area is shorter without readers.** Upgrade old OCR, the queue
  order with the library scan, and the queue page's switches fold under a line each;
  in Library, Uploads, caches and conflicts and Lease fold too, and open with a "Needs
  attention" badge by themselves when there is a conflict, a held or failed upload, or
  a lease in standby, lost or failing. Uploads held while Bunko first reads and claims
  the library are expected and raise no badge (the outbox's `attention`). With readers they are open as before. The two
  buttons that both said "Save queue settings" are "Save queue order and scan" and
  "Save queue page settings"; the Status tab is titled Status; the OCR section says
  "this computer" without readers (the Processors line, the install banner and the
  machine table too). In the desktop app, where Bunko has no network port until
  readers connect, Processors says that another machine can connect once readers do
  (Library → Let readers connect) instead of the command-line steps.
- **The admin panel of a Bunko that does not host readers has four tabs: Library, OCR,
  This computer and Status.** With `server.serve_readers` off, Users, Invites, Audit,
  Analytics, Connectivity and the Settings sections for access, CORS and the catalog are
  hidden and their data is not loaded. Library is the Storage tab (`#storage`, and
  `#library`); OCR holds the Settings tab's OCR section (generations, failed volumes,
  processors, upgrades, queue order, library scan) and the queue page's switches, and
  `#settings` opens it; This computer is the This server tab (`#server`); Status drops
  the Users count. A link to a hidden tab opens Library. **Let readers connect** (the
  Readers switch, reworded) brings the other tabs back at once, and turning it off
  hides them again. `GET /_admin/api/status` says which panel to show (`panel`:
  `serve_readers`, `local_only`, `has_password`), read before any tab appears. With
  readers, the panel is as before, its Storage tab now named Library. The header's
  Catalog link is left out while the catalog is not served.
- **`nar-small` reads with the `r16` model** of `muscgab/manga-ocr-nar-small` (commit
  `8cc14c1`) instead of the model of the repository's first release: +1.0 Composite on
  JMangaBench_Read through the pipeline (95.84 against 94.84; +0.7 on
  `animetext-blocks`), up to 160 characters a block instead of 64, at about the same speed.
  It downloads 218 MB (the author's weights and our weightless graph) in place of the
  first release's 213 MB ONNX file, which a store prune then removes. Its engine
  revision is now 2, so with upgrades on, `nar-small` layers written by a 0.8
  pre-release are read again once.
- **fp32 on an NVIDIA Ampere or newer card now computes in full fp32 (TF32 off) for
  every engine.** The libtorch backend pack turns TF32 off for convolutions and
  matrix products when it starts, so hayai-nova and paddle-manga at fp32 on such a
  card may read a little slower than before and their output may differ slightly.
- **OCR on this machine runs in a process of its own.** The server process no longer
  loads an OCR backend, a model or a GPU runtime: its OCR runs in a worker,
  `mokuro-bunko ocr-worker`, which the server starts with its OCR and whenever there
  is a volume or a benchmark to run (on Linux it shows as `bunko-ocr`). The worker
  exits a minute after its last volume or benchmark and returns its memory, GPU memory
  included. Turning OCR on this machine off, removing the backend or stopping the
  server ends it, and it never outlives the server, also when the server is killed.
  The first volume after a quiet minute waits for the worker to start and open the
  backend.
  - A worker that crashes counts against the volume it was reading, as a crashed
    runner did in 0.5.2 (a failure record, and a strike for a session that finished
    nothing), however long its process takes to exit (the server kills one still
    exiting 2 s after it crashed, and that is still the crash), and the server keeps
    running; the next volume starts a new worker.
    Before, a crash of the backend took the whole server down. The log says `This
    server's OCR worker stopped unexpectedly (<exit status or signal>): N
    session(s) end as a crash, M session(s) end blame-free` (OCR sessions, not
    volumes). A worker that fails before
    it is ready, or before a session's models are loaded, blames that session's
    volumes for nothing and counts no strike: they go back to the queue and their
    generation waits before it tries again. A worker the server kills for a
    cancelled session that never ended blames only that session, and one it kills
    for anything else (it broke the protocol, stopped reading its input or did not
    leave in time) blames none. What the sessions such a kill took down without
    blame were reading waits for the next scan. A session cancelled while its models load is given
    until it is ready to end. A worker killed and still exiting keeps the next one
    back, also across a restart of this server's OCR, so two never share the GPU.
    When this server's OCR cannot start at all, it is tried again after 30 s,
    2 min, 10 min, then every 30 min while OCR on this machine is on.
  - Choosing another OCR backend, or an install of one finishing, restarts only this
    server's OCR, never the server.
  - Each worker runs with the OCR settings the server runs with when it starts the
    worker (the backend, `serve --ocr` winning, `ocr.concurrency`,
    `ocr.vulkan_backends`), never the config file's, so its jobs always match the
    scheduler's lanes and a setting applied in the admin panel takes effect at the
    next worker start. A backend pack
    installed by hand with `install-ocr` while the server runs is used the next time
    the worker starts (to use it at once, turn OCR on this machine off and on in
    **This server**). A worker that offers other engines or devices than this machine
    registered with (models pruned, a pack added, a GPU no longer found) gets it
    registered again once its volumes in flight and a benchmark it runs are done, new
    volumes held meanwhile.
  - The admin panel's **This server** plans the engines and models on each request
    from the configuration and the files as they are, so a model download or a
    generation change shows at once. What the compiled packages run on and the Vulkan
    runtimes are as the worker found them when it last started, and it says so;
    before its first start, or once the packs it saw were removed or replaced, the
    compiled packages are not known. A pack is "in use" only while the worker that
    opened it runs. The machine overview's JSON gains `as_of` (seconds since that
    start, null when there is no such report), `worker_running` and
    `worker_last_exit` (how the last worker ended, and whether it left as told,
    crashed, or was killed by the server and why; the page says the last two);
    Remove's answer
    loses `deferred` and the packs lose `removing`.
  - An update (automatic, or **Update now**) holds new OCR work and benchmarks, then
    waits up to 90 s for the worker to exit before it switches the backend pack; no
    worker starts during the switch. A worker still running after that keeps the
    pack: nothing is switched, and the update fails with that reason (the automatic
    one tries again later). An **Update now** that fails, or whose request is cut off
    (the tab closed, a proxy's timeout), lets the held work go again and can be asked
    for again; one cut off after its install worked is still audited and still
    restarts the server into the new release.
  - The worker's log lines are in the server log with their own level and target, as
    when the OCR ran in the server, and the server logs when a worker starts
    (`This server's OCR worker started (pid N, X s)`), stops when idle (`This
    server's OCR worker stopped: idle for 60 s`) and stops unexpectedly.
- **nar-small and charspot-small use the whole CPU on big hosts.** These engines read
  one text block at a time, too little work for one reader with many threads, so they
  kept only about 6 cores busy however big the host. Now many one-thread readers share
  the loaded model, sized from the physical cores and split with the detect stage. On a
  24-core host, nar-small on AnimeText blocks reads about 3x as many pages a second
  (1.8 to 5.8 on a test volume); on a 16-core desktop, 1.5 to 2.7. The text is the
  same. The startup benchmark now widens or narrows that stage instead of calling it
  impossible to widen, and `pools.stage_workers.engine` sets its width. hayai-nova and
  paddle-manga are unchanged.
- **A generation's upgrades run at that generation's place in the queue.** An upgrade
  replaces OCR a volume already has: an older main `.mokuro`, or a layer Bunko wrote
  at an older engine revision. Upgrades now run right after their generation's missing
  files and before the next generation's, so the primary's upgrades no longer wait
  behind every job of every layer, and an outdated layer no longer takes turns with
  the layer's missing files. A volume with no OCR still comes before one with old OCR.
  With many old main files and upgrades on, every layer now waits for the primary's
  upgrade pass, and a session on a layer drains when upgrade jobs appear, as it does
  for the primary's missing files.
- **PP-OCR manga v0.3.** The line detector and the CTC recognizer every engine reads
  with are now [PP-OCRv6 manga v0.3](https://huggingface.co/Kellenok/PP-OCRv6_manga):
  cleaner line boundaries, fewer boxes on artwork, and a dictionary that covers all of
  JIS X 0208 levels 1 and 2 (19,053 characters, 345 more kanji). Its authors measure
  the end-to-end error rate on manga pages at 5.98% against 6.71% for v0.2. The
  optional language model that comes with v0.3 is not used: its authors mark it
  experimental. The files (23 MB) are downloaded once after the update, beside the
  v0.2 ones.
- **Every engine's output revision is now 2**, because every engine reads the new
  detector's lines. With `ocr.upgrade.enabled`, primary OCR written at revision 1 is
  redone; without it nothing is redone and new volumes simply get the new models. A
  processor still on an older release is offered no work until it is updated (the
  library tells it; `auto_update` does it).
- **OCR corrections have their own layer names.** Edits never touch a volume's main
  OCR file. `<Volume>.edit.mokuro` (and `edit-2`, `edit-3`, …) are an account's own
  corrections: any account that can save progress, `registered` included, writes,
  deletes and renames its own, and only to another correction name (plain `.mokuro`,
  not `.gz`); they are never listed in the volume manifest or counted as the volume's
  layers. Each account gets its own copy at the same address, kept under
  `users/<name>/edits/` (a cloud library's progress user's is the cloud file itself, so
  a reader reading the cloud directly shares it); nobody sees another's. They follow
  their volume when it is renamed, moved or merged (in Bunko or in the cloud folder; a
  name already taken there moves in as the next free `edit-<n>`) and go when it is
  deleted. A correction
  or curated upload needs its volume's `.cbz` beside it (409 otherwise) and a JSON body
  with `pages` and no `ocr_engine` (422), at most 32 MiB. `<Volume>.curated.mokuro` holds corrections shared with everyone: editors,
  inviters and admins publish it on any volume, an uploader on the volumes it
  uploaded, a first upload included. `curated-<n>` names are refused (a volume rename
  still moves them along under the same name); OCR generations can no longer take any
  of these names (see Breaking). A library on this disk
  that already holds `<Volume>.edit.mokuro` files gives each, at start, to the account
  the audit log shows wrote it last; the Library tab counts the ones with no such
  account ("N correction files have no owner"), which nobody sees. In a cloud library
  they are the readers' progress account's, and are counted while none is chosen.
  Layer names are matched exactly as
  written: `Vol.EDIT.mokuro` is an ordinary shared file. When a cloud folder's two
  spellings both have a different `curated` file, the younger one moves in as
  `curated-2`, as `edit` already did.
- **`history` is a reserved series name, in any spelling.** `/mokuro-reader/history`
  is each account's reading history now, so a series folder named `history`, `History`
  or any other spelling of it in a library on this disk can no longer be reached;
  `doctor` warns about it (and the server logs it at startup) with the rename to make.
  A cloud folder's `history/`, in any spelling, is never compiled, counted or
  case-merged as a series, never OCR'd and never given covers, whatever its files are
  named, and its changes keep the cached library listing. The server logs a cloud folder's `history/` series with the
  rename to make once the folder is in sync.
- **Bunko merges duplicate folders in Google Drive and MEGA libraries, and merges
  never pause it.** Google Drive and MEGA can hold two `mokuro-reader` folders, or two
  copies of a series folder, side by side. Bunko now merges them itself, the way
  Mokuro Reader does, once neither has changed for a while: everything moves into one
  copy (the oldest; for the `mokuro-reader` folders, one directly in My Drive or the
  Cloud Drive first), a file found in both keeps its most recently written copy and
  puts the other in the provider's trash (an edited `.mokuro` too; a `series.json` is
  merged into the series first),
  `volume-data.json`, `goals.json` and `positions.json` keep both copies, and each
  emptied folder goes to the trash (never a permanent delete). The Library tab lists
  them under **Recent merges**; `storage.library.dedup: false` turns this off. Its
  `.mokuro-bunko.json` says `"dedup": true`, so a reader can leave the merging to
  Bunko. When the reader merges them instead, or both do at once, Bunko no longer stops
  the library as if it had been wiped: the emptied copy is dropped quietly, whether
  the merge happens while Bunko runs or while it is stopped, as long as everything it
  held is still in the other copy. A folder
  removed with volumes found nowhere else still pauses the library for the admin, as
  before. Bunko now writes into the same `mokuro-reader` folder the reader does (one
  directly in My Drive or the Cloud Drive first, then the oldest; a
  `Backup/mokuro-reader` is still read and never merged), and follows it there when
  another one becomes that folder; where one file exists twice it shows the most
  recently written copy, the one either merge keeps. Deleting one copy
  of such a file through Bunko no longer makes the volume disappear from the
  catalog while the other copy remains.
- **Bunko and Mokuro Reader agree on what a `.mokuro` beside a volume is.** One rule
  now decides it everywhere Bunko looks (deleting a volume, the OCR upgrade, cloud case
  merges, the cloud queue file, upload ownership, the OCR queue, the catalog's "OCR
  pending"), the same rule the reader uses, with
  shared test cases in `interop/contract/sidecar-names.json`: `.mokuro`, `.mokuro.gz`
  and `.cbz` match in any case (`Vol 1.MOKURO`), a volume's name matches in any case or
  Unicode form (`vol 1.mokuro` beside `Vol 1.cbz`), only a `.cbz` makes a name a volume,
  and a layer's id is matched exactly as written (`Vol 1.Upper.mokuro` is no layer),
  digits-only ids included (`Vol 1.5.mokuro` is layer `5` of `Vol 1` unless
  `Vol 1.5.cbz` exists). Deleting a volume still never takes a file whose name belongs
  to another archive, of any extension, and on a disk that can hold `Vol 1.cbz` and
  `vol 1.cbz` side by side each keeps the files spelled exactly like it; a file spelled
  like neither (`VOL 1.mokuro`) belongs to neither and is never deleted with one.
- **A WebDAV library on this computer needs no "Allow http".** A plain `http://` URL
  whose host is `localhost`, `127.x.x.x` or `[::1]` (a server on the same machine, such
  as an rclone or Nextcloud container bound to loopback) is accepted without
  `allow_http` / `--allow-http`, in the wizard, the admin panel, `library connect` and
  the config file; any other `http://` URL still needs it.
- **Internal: the library goes through a storage seam.** Every library file access in
  the server, the WebDAV layer and the metadata compiler now passes through one
  interface (`bunko-store`), so the library can live somewhere other than the local disk
  in 0.8. Local libraries behave exactly as before.
- **Upgrades no longer skip a main OCR file for an unmarked change, and keep no copy of
  it.** With the generation upgrade on, an outdated `<Volume>.mokuro` in a family listed
  under `ocr.upgrade.replace` is replaced outright, even if a person or Mokuro Reader
  1.10.0 changed it without marking it edited (a file marked edited is never replaced:
  see "an EDITED file is never replaced" below). No copy of the old file is kept: on a
  cloud library it goes to the provider's trash, or its version history where it keeps
  one; on a library on this disk it is gone. So corrections Mokuro Reader 1.10.0 saved
  into a main OCR file are replaced when an admin turns upgrades on. Upgrades stay off
  by default, and the Mokuro Reader release that pairs with 0.8 moves a device's own
  1.10.0 corrections into its `edit` layer once. A file whose recipe cannot be read is
  still never upgraded. Every OCR file Bunko installs now carries a seal,
  `ocr_engine.seal`, a hash of its pages and its `ocr_engine` block (RFC 8785 canonical
  JSON, so Mokuro Reader and other tools can check it too; test vectors in
  `interop/contract/seal/`). Renaming the volume or series, re-saving the file with
  other formatting, or moving the library to another Bunko keeps the seal; changing any
  OCR text breaks it. A layer is copied in as the new main file only when its seal
  proves Bunko wrote it and its own file carries the matching stamp (a stamp alone
  proves nothing: anyone who can write the file can add one), and layers without a
  stamp (a reader's edits, any hand-made layer) are never used or deleted. The admin
  page's list of edited volumes and the "Upgrade anyway" button are gone, as is the
  `force` option of `POST /api/ocr/upgrade/<volume>`.
- **OCR files say which revision of their engine made them, and when.** Every file Bunko
  installs carries `ocr_engine.revision` (an engine's output revision, raised only when
  its output changes; a file without one, such as every 0.7 file, is revision 1) and
  `ocr_engine.created`, both inside the seal. Processors announce the revision of each
  engine they run, and one with an older revision than the library's is offered none of
  that engine's work (the log and the queue say so) until it is updated; processors from
  0.7 count as revision 1.
- **A raised engine revision upgrades that engine's OCR; an EDITED file is never
  replaced.** With the generation upgrade on, a main OCR file of the primary's own
  recipe at an older revision is upgraded even if its family is not listed (Bunko's
  sealed file is replaced with no copy), and so is a generation layer Bunko wrote at
  an older revision, in place. A file Mokuro Reader marked edited (an `edited` block)
  is never replaced or copied, whatever stamp or seal it carries, and never used as
  the new main file; the admin page counts these. When its OCR is outdated, the new OCR
  is written beside it as `<Volume>.<primary generation>.mokuro` (for example
  `Vol 1.hayai-nova.mokuro`), sealed, and becomes the main file only if the edit mark
  is removed. A reader's edited file does not say which OCR it started from, so with
  `mokuro-legacy` listed (the default) each edited volume gets this once. The format is
  in `docs/design/sidecar-provenance.md`.
- **OCR never writes `<Volume>_1.mokuro` beside a file already there.** When a
  `.mokuro` arrives at the destination while its OCR runs (a reader renaming a volume,
  a person's upload), that file stays and the result is discarded (audited, not a
  failure, and the volume is not queued again); only Bunko's own sealed output of the
  same engine at an older revision is replaced in place. Numbered files an earlier
  version left (`Vol 1_1.mokuro`, `Vol 1.fast_1.mokuro`) are cleaned up after each OCR
  pass when Bunko can tell it wrote them for that volume (sealed, or in its OCR
  records, and naming the volume it belongs to, so a volume a reader is renaming to
  `Vol 1_2` is never taken for one): renamed to the name readers match when that is
  free, removed when it is taken (to the provider's trash on a cloud library, and only
  once the cloud listing is settled). Others are left alone, counted in the admin OCR
  status (`orphans_unproven`), and not read again until they change.
- **Renaming a volume in Mokuro Reader 1.10.0 keeps its OCR seal.** That reader
  rewrites the main OCR file without its `ocr_engine` block when it renames a volume.
  When such an upload over WebDAV has exactly the pages of Bunko's sealed file (the one
  it replaces, or the one of the same volume in that folder), Bunko puts the block back
  and seals it again, so the upgrade still knows Bunko wrote it. Corrections that reader
  saves into the main file still land there, and an upgrade replaces them with no copy.
- **Internal: the interop rig runs the reader against Bunko on every PR.** The
  `Interop` workflow builds the testing server, cloudsim and the Mokuro Reader commit
  `interop/reader.ref` pins (it fails, naming the file, until that pin exists), then
  runs the rig in six legs: `dav,api` on a local library, `bridge,direct,shared` on
  each of Google Drive, OneDrive, MEGA and rclone, and the `cloud` suite on all of
  them, uploading each leg's results and logs. It also runs on pushes to
  `0.8/remote-storage`. A PR that bumps `interop/reader.ref` is how a new reader is
  taken in.
- **Archives made on macOS keep their real member names.** Archive Utility writes UTF-8
  names without marking them as UTF-8. Damage reports from upload and processor
  verification now show those names as written instead of as mojibake, and on a local
  library a new cover for such an archive is the first image by its real names (covers
  already made are kept). A cloud library still picks by the names as Python's zipfile
  reads them.
- **A member that inflates past its declared size is damaged.** Processor verification
  passed such a member when its checksum matched; it now reports it as damaged, as the
  upload check already did.
- **An upload whose zip directory has a malformed extra field is refused as damaged.**
  An extra field that runs past its directory entry used to be ignored at upload. The
  library's own archive reader already refused nearly every such archive.
- **Dependency updates**: zip 9, rcgen 0.14, windows 0.62, windows-sys 0.61.

### Fixed
- **A first-run benchmark no longer holds the first volume for minutes.** A fast card
  with a small library fed its 3-page sample 64 times, found the window short, and
  grew the run by one (x65, x66, … about 13 s each), every trial starting over; and
  narrowing a stage was held to the rate before narrowing, so a stage was narrowed
  step by step back below its fastest setting. A trial's run is now sized from the
  measured rate with a margin, carried over to the next trial and stopped once its
  window is full; narrowing is held to the fastest trial so far; and an automatic
  benchmark starts no trial after 120 s, using the best measured by then. Measured on
  a Radeon RX 9070 XT with the 3-page sample: 10 min 31 s before, 1 min 44 s after.
- **The setup's install step keeps its parts** when the optional Vulkan pack is fetched
  after the backend's install: the pack is one more row, marked optional, and the
  status no longer drops to one row "already on this computer".
- **Bunko knows its own login item on Windows.** The Startup shortcut is read as the
  shortcut format lays it out (the working folder and the relative path the tray
  writes, a path relative to the shortcut's folder, or the local path Explorer and the
  install script store, in the system code page), so "Start Bunko at login"
  shows ticked for this program's item, also one made by 0.7, and unticking removes
  it. Before, the box showed unticked beside an item it had just written. The tray's
  "Start at login" agrees: ticked only for this program's item; beside another copy's
  it shows unticked, and ticking it puts this program's item in place of the other
  (a click no longer removes another copy's item unasked).
- **A setup quit half-way opens again at the next start.** A tray that finds its
  library's setup still owed opens the setup page once (in Bunko's window, or the
  browser where there is none), and its menu reads "Finish setup…" until setup ends.
  The library chosen before the quit, and a typed folder, are offered again
  (`<storage>/.setup-draft`: the kind and a folder path, nothing else; removed when
  setup ends).
- **The OCR step's download counts NVIDIA's CUDA libraries** where the install fetches
  them beside a pack from the install folder (a further 1.3 GB on a CUDA pack), as its
  own part; where the size cannot be read the total says "more than". The install's
  log and status lines count sizes as the page does (1 MB = 1024 x 1024 bytes), so the
  two give the same figures. A pack copied from the install folder (or the files
  bundled with Bunko) is named so and not counted in "Downloads about".
- **A missing pack in the install folder is looked for again by itself** every few
  seconds and on "Check again", and the message names where the folder was set (the
  environment variable or `ocr.install_from`); it no longer asks for a reload, and it
  stands above the presets, in view on a 1024x768 screen.
- **The folder step looks at the folder again when it is shown** (after Back, and
  after a resume), and Next waits for a folder.
- **A processor that cannot update itself** (a container, a package manager's install)
  and finds the library on a newer release says to update the way it was installed,
  not to turn on automatic updates that are already on.
- **`MOKURO_UPDATE_CHECK=false` turns automatic updates off again** (unless
  `MOKURO_UPDATE_AUTO` says otherwise), as the file's `check: false` does.
- **An unfinished wizard resumes into the install step only for the install it asked
  for**, and the hosting setup resumes at its first owed step; `complete` refuses a
  hosting setup that never said whether readers connect, or who may join.
- **An asked-for OCR install that keeps failing stops after 3 failures** at the starts
  that follow, saying so with a Retry (a Retry starts the count again); the wizard's
  button after a failure says what it does ("Finish, and try the install again
  later"), and the setup reports an install it started as running.
- **An install folder without this computer's pack is said before Install**
  (`ocr.install_from`): the OCR step names the folder and the file it looked for.
- **The library folder field's look:** a huge folder stops being read at the walk's
  limit, the write probe runs only where the answer needs it (a library or an empty
  folder), a client has one look running at a time (a later one replaces one still
  waiting), and for a browser on another computer links out of
  `storage.library.folder_roots` are not followed.
- **Windows file addresses in the folder field:** `file:///C:/Users/x/My%20Manga` and
  `file://C:\…` are read as the local folder `C:\Users\x\My Manga`, and the suggested
  Mokuro Reader folder is named as it is on disk on a file system that ignores case.
- **A Quit could leave a cloud library's marker "active"** when it came while the lease
  was writing a heartbeat that waited for the OCR queue's snapshot (up to 5 s, as long
  as a Quit waits for the "released" write): such a heartbeat now stops waiting when
  the Quit shuts the fence.
- **A card named "NVIDIA GeForce …" read "NVIDIA NVIDIA GeForce …"** in the setup, This
  computer and the desktop app's pages: a vendor the name starts with is not repeated.
- **Bunko's window could be larger than the screen** (a 1024x768 screen): its size and a
  remembered position are fitted to the monitor it opens on, with room for the frame
  and a task bar. On Windows it is fitted to the monitor's work area with the frame as
  measured, so it stays above the taskbar, and opens in the middle of that area when
  no position is remembered.
- **A close request from the system was logged as "menu: quit_on_signal"**; only where
  it came from is logged now. Option groups (the pairing page's certificate question)
  no longer show the browser's own fieldset frame.
- **The setup's OCR hint named the admin panel's "This server" tab** where a Bunko
  that serves no readers calls it "This computer"; the hints now name the tab the panel
  shows. The setup and This computer also accept the Vulkan backend they offer
  (choosing it was refused).
- **A library folder path is taken as it is pasted.** Windows' "Copy as path" (the
  path in quotes), a file manager's `file://` address and spaces around the path were
  refused as "not a full path" by the setup wizard and the admin panel; they now name
  the folder (`library connect` over the setup and admin APIs alike).
- **The desktop app**: on Windows a simple setup no longer sets off the Firewall's
  "allow public and private networks" question (it opens no network port); the tray's
  Quit (and on Windows a close request, a logoff) stops the setup app too; a portable
  copy sets itself up even when another install on the PC is set up; "Open admin
  panel" and "Open library" before the setup is done open the setup; the Windows
  programs carry the name "Mokuro Bunko".
- **The tray's log keeps what Bunko's window reports** (addresses cut to scheme, host
  and port), and says why a page opened in the browser or no setup opened. Its menu
  reads "Library: setup not finished" until the setup is done, not "Idle".
- **Bunko's window on macOS 14 and later keeps its cookies and storage per copy** of
  Bunko (named from its data folder), not in one store every copy of the app shares.
- **A restarted Bunko writes nothing to a cloud library before its claim.** The
  lease state the previous run left let writes through for up to half the lease
  time after a restart, even when another Bunko had taken the library over
  meanwhile; and on MEGA, a replace a crash had interrupted removed the old file
  while another Bunko held the library. Both now wait until this Bunko holds it.
- **On MEGA, the file a replace leaves behind is always removed.** A replace on MEGA
  writes the new file first and removes the old one after. When the provider failed
  for a moment at that last step (a dropped connection, a rate limit), the old file
  stayed beside the new one for good; and a stop at the wrong moment could forget the
  step altogether. The removal is now tried again until it goes through, and is not
  forgotten while it is still owed.
- **A disconnected cloud library's folder is removed even when the first try fails.**
  The start after a Disconnect removes the store's folder; when something in it could
  not be removed (a file still open), the mark that asks for the removal could already
  be gone, and the rest of the folder stayed for good. The mark now goes last, so the
  next start tries again.
- **The setup wizard tells a browser on another computer by its address, as the server
  does.** A browser that reached Bunko through this computer's loopback under another
  name (a mapped name, a proxy on the same machine) was offered Browse… and read "The
  folder's full path on this computer", while the server treats it as another computer
  and refuses both. `GET /setup/api/options` says `this_computer`, and the wizard's
  folder step and its cloud sign-in go by it.
- **The setup wizard in the desktop app waits for the restart on its own pages** (it
  asked for `api/health`, which the app's pages do not have).
- **The setup wizard's Connect button works after Back.** Going Back from a Connect
  step while a sign-in or a folder Check was still running left Connect (and "Use
  this folder") greyed out for every library chosen afterwards, Google Drive, OneDrive
  and MEGA included, until the page was reloaded. The server's browser sign-in also
  kept waiting for five minutes, and finishing it in its tab still connected that
  library. Back now stops the sign-in and closes the tab it opened, and the step's
  button is enabled whenever the step is shown.
- **Choosing a folder in the setup wizard's Browse… list checks it.** The list's "Use
  this folder" only copied the path into the field, and a second "Use this folder"
  under the field had to be pressed; it now goes on to the Check. The Check names a
  folder library once (it showed the path twice).
- **"This computer" in the setup wizard replaces a library connected earlier in the
  same visit.** After a folder or cloud library had been connected, Back and "This
  computer" kept the connected library: the page went by what the server had said
  when it opened.
- **The setup wizard's folder step fits where the browser is.** A browser on the
  server's own computer reads "The folder's full path on this computer. Browse… lets
  you pick it."; any other browser reads that the path is the one on the computer
  Bunko runs on, with the Docker mount example. Before, everyone read "The full path
  as this server sees it" and the Docker example.
- **The setup wizard's MEGA step says what it asks for:** "The email and password of
  your MEGA account." (it read "Your MEGA account, once."). A browser sign-in whose
  tab a pop-up blocker stopped now says to open the sign-in page, not "in the tab
  that opened"; and the tab is no longer closed when the server's first answer is
  that the sign-in is still starting.
- **First-run setup skips the setup code only for a request addressed to this
  machine.** Until an admin exists, `/setup` needed no code for any connection from
  this machine's loopback address, whatever host the request named. It now also wants
  the request to name this machine (`localhost`, `127.0.0.1` or `[::1]`, any port) and
  to carry no proxy forwarding headers; any other request is asked for the setup code
  from the server log, as one from another computer is. The admin without a password
  (a server listening on this computer only) follows the same rule. The desktop app
  and `http://localhost:<port>/setup` are unchanged; a reverse proxy on the same
  machine, or another name for it, now needs the code.
- **Provider errors no longer include the address of the request.** A transport error of
  the OneDrive, Google Drive and WebDAV backends (and of the MEGA download stream) carried
  the request's URL into log lines and the admin UI, and an upload session's address or a
  download redirect works for a while without a sign-in. The error now names the operation
  instead ("upload session", "download"), and the upload-resume state of both cloud
  backends prints its session address as `<redacted>` in debug output.
- **A volume deleted or renamed in a cloud or local-folder library no longer comes
  back for a moment.** When the library's change check had read the folder just
  before Bunko deleted, renamed or rewrote a file, and what it read was taken in just
  after, the file reappeared as it was until the next check (seconds on a local
  folder, up to the poll interval on a cloud store): a deleted volume was listed again
  and its pages answered, a renamed one showed under its old name (or under both), a
  rewritten file showed its previous version. On Google Drive, OneDrive and MEGA what
  the server keeps about a renamed volume (its upload and OCR records, its identity)
  followed it back to the old name and stayed there. Bunko now looks at such a file
  once more before it believes the older view; that costs one extra request, and only
  when the two meet.
- **Turning OCR on this machine off returns its memory and GPU memory.** Its models
  were freed, but the backend and the GPU runtime it had loaded, and the memory and GPU
  memory they held, stayed in the server until a restart. They are now loaded by this
  server's OCR worker, which exits when OCR on this machine is turned off, and a minute
  after its last volume.
- **Processors give memory back after each session.** The buffers a session freed when
  it ended stayed in the C allocator's arenas until the next volume. Every processor,
  this server's OCR worker and a remote `processor serve` alike, now hands them back
  to the system when a session ends (on Linux).
- **The scheduler no longer keeps every ended session.** It remembered each session
  that ended, to answer a late result for it, and never forgot one, so a server that
  ran OCR for a long time held one more entry for every session. It now forgets them
  after an hour, and keeps at most 4096.
- **The server gives memory back after a busy spell, and a few readers no longer keep
  it high.** Each thread of the server's request pool kept the memory its last
  requests had used (folder listings, the catalog's library page, file read buffers)
  for as long as the thread lived, a light steady trickle of requests (a few open
  reader tabs) kept all 64 of them alive, and SQLite's memory sat in the C library's
  heap beside it. On a synthetic library of 12,800 volumes the lite server held
  0.55-0.65 GiB of anonymous memory during a burst of 128 clients and 0.39-0.45 GiB at
  ten requests a second, against a budget of 64 MiB. A thread now hands its unused
  memory back when its work on the pool ends (all of it to the system after work that
  built a large page, after a pause or after many small pieces; to the allocator's
  shared pool after small work), idle threads of
  the pool exit after 2 s instead of 10 s, freed memory is returned to the system every
  few seconds even when nothing else runs, SQLite allocates through the server's
  allocator with its page cache in one 8 MiB region, and transparent huge pages are off
  for the server process (the processes it starts, this server's OCR worker included,
  turn them back on). On the same library and load the server's anonymous memory now
  peaks at about 150-160 MiB during the burst and sits at 39-45 MiB at the trickle
  and idle afterwards, on glibc and in the static musl build of the lite image alike
  (the mapped program adds up to 28 MiB of resident memory). Cutting the transient
  allocations on WebDAV listings, path-case lookups and the catalog's library page
  (direct XML and JSON writing, writing the gzip header in place, and streaming
  root-folder lookups without building full fold tables when no case-variant collision
  exists) keeps those requests below the forced release threshold under load: on a
  12,880-volume library with `Accept-Encoding: gzip` on every request (as the reader
  sends), the full mix uses roughly 0.38x the instructions and 0.55x the CPU per
  request of the pre-budget server (13.3 page faults per request down from 181.6 on
  the initial memory-budget build; 0.32x instructions and 0.52x CPU on identity
  requests), while keeping peak (~162 MiB), trickle (~40 MiB) and idle (~37 MiB)
  anonymous memory well within budget.
- **The first metadata pass over a cold library no longer spikes past the memory budget.**
  Compiling a volume's metadata used to read its `.mokuro` / `.mokuro.gz` sidecar whole
  into memory and parse it into a full JSON tree before taking the few fields and counts
  `series.json` needs: a single dense 28-64 MiB sidecar held 310-680 MiB of anonymous
  memory. The metadata compiler now streams each sidecar through a 64 KiB buffer,
  hashing its exact bytes and extracting the needed fields and character counts in one
  pass without building the JSON tree. On a cold library with 32-64 MiB sidecars (plain
  and gzipped), peak anonymous memory during the first pass drops from 652-677 MiB to
  17 MiB (well inside the 256 MiB peak budget) and the pass runs roughly 3x faster, with
  byte-identical `series.json`, `catalog.json` and cache rows.
- **The OCR walk no longer downloads every sidecar again after a start or a settings
  change.** With generation upgrades on, every walk asks of each volume whether its main
  `.mokuro` is outdated and whether each generation layer is Bunko's own output at an
  older revision. Those answers were kept in memory only, cleared by every saved OCR
  setting and lost at every restart, so the next walk read every sidecar again (some of
  them two or three times: a layer was read once to judge it and again to prove it, and
  a current volume's layers were all read to find the few an earlier beta kept). On a
  cloud library each read is a provider download, and a large library has more sidecar
  bytes than the store's small-file cache (`cache_mb`) holds: a library of thousands of
  sidecars downloaded them all again, for an hour or more, after every start and every
  settings change. What the census needs of a sidecar (its recipe block, revision, pages
  and seal) is now read once per version of the file and kept in `mokuro.db`
  (`sidecar_facts`): a settings change and a restart read no unchanged sidecar again,
  and the walk owes what a census reading every file owes. A sidecar the reader
  replaces (in place, or MEGA's delete-then-upload) is read once at its new version. A
  file renamed or moved on Google Drive, OneDrive or MEGA (a case rename, a series
  folder renamed) keeps its version, which names its bytes there, and is not read again.
  On WebDAV and a connected local folder the version is the file's mtime and size (or an
  ETag the host makes of them), which two files can share: a renamed file is read once
  under its new name, never judged by another file's facts. There, as on a local disk,
  a file written within the last 3 seconds is read again until it is older, so two
  writes within one tick of the clock are never taken for one. What is kept is only a
  hint: removing a layer an earlier beta kept, replacing an outdated main sidecar and
  promoting a layer to the main read the file again under its write lock and decide on
  those bytes, and keep what they read. A main a reader marked edited since is never
  replaced (an upgrade job's result goes beside it), a layer is promoted only when its
  pages are the archive's, and a kept layer a reader marked edited stays. The facts of
  files that are gone or changed are pruned after a walk, never while the library folder
  itself is missing (a disk or share not mounted yet). Layers no generation writes are
  no longer read for the earlier beta's clean-up unless their name is one it gave.
- **A cloud library upgraded from a 0.8 pre-release lets go of its root queue file.**
  The pre-release wrote `.mokuro-queue.json` at the library root, and its writes of
  that file stayed in the outbox across the upgrade. One still on its way was sent
  after the upgrade. Writes whose bytes had been lost stood in the Storage panel as
  failed for good (attempts 0, "the staged bytes cannot be read"), each with a
  `failed-op` conflict. At startup these writes are now dropped, whatever their state,
  and so are the conflicts they left. The lease holder then deletes the file, as it
  already did for a leftover with no writes pending.
- **Two writes of one file staged at once no longer lose both.** This is how the
  pre-release lost those bytes. Its two queue-file writers could stage the file
  together. The newer write superseded the older one in the middle of its staging,
  which removed the older write's bytes. The older write then saved itself again
  without its bytes, failed at upload, and also superseded the newer write. A write
  now supersedes only older writes of its file. A write superseded while it is being
  staged stays superseded. This applies to every coalesced write: queue files,
  `series.json` and `catalog.json`.
- **A write whose bytes are gone no longer stands failed for good.** Such a write can
  never be sent. A status file's write is dropped, because Bunko writes the file again
  when it is due. Any other write, such as an OCR result or a compiled file, is
  reported as a `lost-write` conflict that names its path. A write whose bytes changed
  after staging, or are there but cannot be read (permissions, an I/O error), still
  fails and keeps its bytes for a retry or the export.
- **A series queue file that had just landed is not written again after a restart.**
  The store recorded that a series file's upload had landed only at the sink's next
  look, so a server stopped in between (milliseconds as a rule, seconds when a look was
  slow) started again believing the previous version was the last one written, and
  uploaded the file once more under a new revision. A landed write is now recorded
  before its operation counts as finished.
- **The series queue files wait quietly for the OCR queue.** Until the scheduler's
  first walk of the library was over (an hour on a large cloud library), the store's
  series-file sink asked it for the queue about a hundred times a second. It now asks
  once a second. The admin storage status (`library.storage.series_queue`) shows the
  sink's state: `waiting_for_first_walk`, `adopting`, `fenced`, `writing`, `idle`,
  `no_source`, or `off` with `status_files: false`. It also shows the files the sink
  wrote, its backlog, and when its last window ran, so a library with no series files
  yet says why.
- **Turning this server's OCR off stops it at once.** With OCR on this machine turned
  off mid-queue (This server, the OCR settings or the setup wizard), the server went on
  claiming volumes for its own OCR for minutes: the setting retired only its idle slots,
  the busy one stayed and its session never drained, so it kept fetching archives from a
  cloud library, reading them, weighing itself when placing volumes ("this server would
  take ~Ns") and showing as a machine. It now stops in the same step: the volumes it was
  reading are cancelled and go back to the queue unrecorded, where a connected processor
  (or this server, turned on again) takes them; nothing it was running is installed (a
  finished result already being moved into place still is); its OCR worker exits,
  returning its memory and GPU memory; and what its sessions left in `.processing` is
  removed. It is no machine of the queue page, the admin panel or the placement any
  more, and nothing starts it again while it is off (an OCR backend install that ends
  included). Turned on again, it starts without a restart. A restart for another OCR
  backend sweeps the old sessions' leftovers the same way. A cloud archive fetched for this server's OCR after
  its claim went back no longer returns another processor's claim of that volume to the
  queue (that processor's result was then thrown away as late). A benchmark of this
  server cut short by turning it off now says "OCR on this machine was turned off"
  instead of "local disconnected". Turning it off, or stopping the server, no longer
  logs each volume it was reading as a failure (a WARN "volume failed: the OCR pipeline
  stopped before this volume did" and an ERROR "the pipeline failed"): a stop is an
  INFO "cancelled" line, and a pipeline that really breaks is still an error. A server
  stopped right after turning it off waits for its OCR engine to shut down, as it does
  otherwise, instead of exiting with it half torn down.
- **Removing this machine's OCR backend stops its OCR first.** This server's Remove
  deleted the backend packs and left OCR on this machine on: it went on reading volumes
  from the libraries still loaded in memory, and only a restart stopped it. Remove now
  turns OCR on this machine off first, as its toggle does (saved, so nothing installs a
  pack again until it is turned on), waits for it to stop, and then removes the packs;
  the panel says so before and after (and how many volumes went back to the queue), and
  shows the toggle off. Remove is refused while an install or the optional Vulkan
  pack's fetch runs, before anything changes. A pack is never left half deleted: it is
  renamed out of the packs first and deleted after, and what a deletion could not
  finish goes at the next start. Every pack goes at once, on every system: the server
  has none open, since this server's OCR runs in a worker process of its own, and
  Remove waits for that worker to exit. One that has not exited 10 s later refuses the
  removal ("This server's OCR is still stopping: try again in a moment") before
  anything changes. A removal an earlier 0.8 build put off to the next start
  (`backends/.remove-at-start.json`) still happens at the next start.
- **A processor that drops off leaves no uploaded result behind.** A processor that
  disconnected (or whose account was disabled or deleted) after uploading a result but
  before saying the volume was done left that result in `.processing` for good: the
  volume went back to the queue, and nothing ever removed the file. Its uploads now go
  with it, as they do when its session ends (a result already being installed stays
  until the install is done).
- **hayai-nova reads at patch budgets 256 and 384 on libtorch and ncnn.** The settings
  offer both, but only the WebGPU runtime read at them: the libtorch packs refused to
  load (`hayai-nova packages are compiled for patch budget 512, not 256`), ncnn refused
  the same way, and the session's CPU fallback then failed with the same pack. Each
  crop is now resized for the row's budget and read in the graphs' 512 patches, the
  rest masked, as a small crop already was. At 512 the text is unchanged. The Vulkan
  self-test reads its goldens at 512 whatever the row's budget, and one verdict serves
  every budget. Backend packs from before this release read 512 only, so 0.8.0 does
  not load them and installs its own (see "0.8.0 needs its own OCR backend pack"). A
  development pack that still reads 512 only stops a session at 256 or 384 with
  `update the OCR backend pack` (`mokuro-bunko install-ocr --force`) instead of trying
  the CPU, and the refusal is no verdict against the Vulkan runtime on that card.
- **A library folder never takes a volume Mokuro Reader is still writing.** The
  reader's Local Folder writes the way Chromium does: an empty file first, then the
  bytes into `<name>.crswap` beside it, renamed over the empty file at the end. Bunko
  held the empty file back only while the swap file was there, so a look at the folder
  between the two steps found a 0-byte volume and judged it (OCR, cover, failure
  record) until the real bytes landed. An empty file written in the last minute is now
  a write in progress, swap file or not (a stamp up to 5 minutes ahead of this
  computer's clock, from a share whose clock runs ahead, counts from when that time
  comes; one further ahead is a wrong clock and holds nothing back). Once older it is
  listed as the empty file it is, without waiting for the next poll. An empty file
  Bunko wrote itself shows at once.
- **A cloud library polls for changes at its active interval while it is in use.**
  The change feed of a Google Drive, OneDrive or WebDAV library was meant to poll every
  30 s (Drive) or 60 s while active and every 5 minutes otherwise, but nothing ever
  made it active, so a volume a reader uploaded straight to the cloud could wait 5
  minutes before Bunko saw it and queued its OCR. The feed is now active for 5 minutes
  after the last of: a WebDAV request through Bunko, OCR work in flight on the library
  (a held queue does not count: only a running claim), or a change in the cloud that
  was not Bunko's own write (a reader writing directly; another install's lease
  marker and queue files do not count). The first of them polls at
  once. `storage.library.poll.active_s` and `idle_s` still set the intervals. MEGA
  pushes its changes and is unaffected. The admin Storage panel and `mokuro-bunko
  library status` show the current interval and why (`Polling: every 30 s (OCR
  running)`), and the admin storage status carries it as `poll`.
- **A processor whose OCR backend works takes work while the optional Vulkan pack is
  missing.** With `ocr.backend: auto` and a GPU, a missing Vulkan pack counted as a
  missing OCR backend, although its runtimes are only more benchmark candidates beside
  the libtorch pack. A processor started the install again at every registration and
  said it was installing, so the library gave it no work. When the Vulkan pack could not
  be downloaded (its release was not published), the install ended without it, the
  processor registered again, and the cycle repeated without end. The Vulkan pack is now
  fetched on its own after the libtorch pack, and the machine stays available while it
  downloads. A failed fetch is a warning with a Retry button, and the machine waits
  5, 15 and 60 minutes and then a day before it tries again; a release with nothing
  published waits a day at once. The wait is kept in the backends directory, so a
  reconnect or a restart does not fetch it again sooner, and neither does turning local
  processing on or saving the backend preference (only Retry does). The server's own
  OCR no longer waits for the Vulkan pack either. Where the Vulkan pack is the machine's
  only GPU route (`ocr.backend: vulkan`, AMD or Intel GPUs on Windows, an AMD GPU with
  no ROCm build, an NVIDIA driver too old for CUDA), its first fetch is waited for as an
  install is, so the machine is not benchmarked on the CPU meanwhile; if it fails, the
  machine runs on the CPU and later tries run on the side. A Vulkan pack installed by
  hand after a failed fetch clears the warning at the next check. A Vulkan pack
  installed on its own also no longer replaces a backend variant picked by hand.
- **A library with a large OCR queue answers a processor's registration at once.** A
  processor that has not benchmarked a row takes none of that row's volumes, yet each of
  its claims looked every one of them up in the library, with several folder listings
  each (index reads on a cloud library). With 10,000 jobs queued, such a claim took
  1.5 s on a local disk and 6 s on a cloud library, about once each time the processor
  opened its socket. The queue page, the reader's queue file and a reader's question
  about a volume also read each processor's profile from disk once per queued job and
  machine, about 0.6 s per build at 10,000 jobs. The OCR scheduler answers registrations and all
  of these one at a time, and the queue page and the queue file are built every few
  seconds, so it likely fell behind on them: a registration waited past the
  processor's 30 s timeout, the processor registered again, and the queue page took
  from seconds to over 30 s. A claim now passes over the volumes of a row whose
  benchmark it has asked for, and a queue estimate reads each machine's profile once
  per row. At 10,000 jobs a processor's arrival now costs the scheduler 20 to 60 ms
  instead of 1.5 to 6 s, and a queue page build 40 to 170 ms instead of 0.2 to 0.9 s
  (`crates/bunko-server/tests/ocr_scale.rs` measures it).
- **A processor that reconnects carries on with its benchmarks.** When a processor's
  link dropped, its queued benchmarks failed, and on its return every one was asked for
  again: each packed a new sample from the library (provider reads on a cloud library,
  each on a helper thread of its own) and logged "Benchmarking ... before it runs there"
  for every row. A processor back within 10 minutes with the same host and catalog now
  picks its line up where it was, and the benchmark it was running is sent again with
  the sample already packed. One back with another catalog, or later, is measured
  afresh, and one back while it still installs its backend waits until it is available.
  A benchmark waiting for its processor's return shows as queued and can be cancelled,
  and a server that stops removes the samples packed for such benchmarks.
- **A processor waits 90 s for the library to answer its registration and open its
  socket** (30 s before). The library's OCR scheduler answers both, so a busy library
  can take longer, and a processor that gave up registered again, which only added to
  the scheduler's queue. The library also waits up to 85 s for its scheduler before it
  opens the socket; it refused the socket after 30 s with "OCR is not running", and now
  says the scheduler is busy when it does give up. 90 s stays under the 100 s a
  Cloudflare tunnel holds a request open.
- **`mokuro-bunko tunnel cloudflare` keeps running without a terminal.** Started
  detached or as a service (stdin not a terminal), it printed the tunnel URL, read end of
  input at "Add tunnel URL to CORS allowed origins?", aborted, and took cloudflared down
  with it. The question is now asked only on a terminal. Without one, the command says
  that it adds nothing and that `--cors yes` adds the URL, and the tunnel stays up. The
  new `--cors yes|no|ask` option (default `ask`) answers the question ahead. A "no", a
  Ctrl-D at the question, or a config file that cannot be saved also leaves the tunnel
  running.
- **A cloud archive fetched for this server's own OCR is used even when its session
  starts to drain meanwhile.** The claim went back to the queue unrun, and the archive
  was fetched again later. A draining session finishes what it accepted, and a claim
  whose archive is being fetched is one of them.
- **The OCR queue file lists the next 100 jobs, soonest first.** It listed the next
  100 waiting volumes with every job each still owed, so a volume near the front
  brought along jobs planned days later. It now lists every running job, the jobs about
  to start and the 100 waiting jobs that finish soonest (to the nearest five minutes,
  so small re-pricings do not reorder the file), grouped by volume, and each volume
  carries only those jobs. A listed volume still shows the jobs no connected machine
  can run, as held. A job left out is still owed, and the volume's manifest lists every
  one. A manifest whose OCR queue does not answer within a second now lists the jobs
  the volume owed when the queue last published its state, with no finishing time,
  instead of saying nothing is pending, which a reader took as "done". A volume the
  queue has not taken in yet (it arrived since, or on a cloud library its archive is
  still being read) is 503 with `Retry-After` until it has. While one machine of
  several takes no new work (its benchmark, a pause, its downloads held), the plan
  gives it no waiting job, so the file no longer reorders itself every few minutes;
  a job only that machine can run is shown held.
- **Windows: no console window flashes while the app runs.** The app
  (`mokuro-bunko.exe`) and the server and processor it starts have no console, so
  every console program they ran was given a window of its own: `nvidia-smi`, which
  the load reading runs every five seconds on a machine with an NVIDIA driver, flashed
  one each time. The same went for hardware detection, for `whoami` and `icacls` when a
  processor is paired, for the `cloudflared` a server starts (its window stayed for as
  long as the tunnel was up) and for an update being fetched. These programs now run
  without a window (#79).
- **A remote processor no longer waits seconds for each cloud archive.** A processor
  fetches a cloud library's archive with a plain GET, and Bunko read it from the
  provider one 256 KiB block at a time until sixteen reads had proven the reader
  sequential; only then did one download of the whole file start. On Google Drive each
  of those reads is a round trip of about 0.4 s, so every archive cost 6 to 7 seconds
  before its bytes flowed, whatever its size, and a fast GPU sat idle between volumes.
  Now a GET body, a copy or a whole-file read tells the store up front what it is
  about to read: a whole file, or a span of at least 4 MiB, is one download (or large
  read-ahead) from its first read. A short Range (one page) still fetches only its
  blocks, and a zip reader moving around an archive still reads block by block.
- **A WebDAV library no longer loses files to a listing the server cut short.** rclone's
  `serve webdav`, like most servers built on Go's WebDAV package, gives up on a folder
  listing when a file vanishes while it walks the folder, and still answers 207 with the
  part it had. Bunko's own uploads to such a server (written under a temporary name,
  then moved into place) made that happen, and Bunko read every file the listing left
  out as deleted: volumes left the catalog and answered 404 until the next poll, a
  running OCR job was cancelled, writes still waiting to upload into those folders
  could be dropped, and a short listing during a full sync could leave them out until
  their files changed. Now an answer that is not one whole listing is refused, and a
  file leaves the index only once the server, asked for it by name, says it is gone;
  otherwise Bunko lists again.
- **The catalog toolbar fits a phone screen.** Below 560 px wide the search box takes
  its own row and the sort and title-language selects share the next with the reader
  settings button; the toolbar was 553 px wide, so the page scrolled sideways at 375 px.
- **The numbered-OCR clean-up decides from the folder listing whether a name is free.**
  It asked the disk whether `<Vol>.<layer>.mokuro` existed: beside a `Vol.FAST.mokuro`
  a case-insensitive disk said yes and the numbered `Vol.fast_1.mokuro` was deleted
  (its OCR lost), a case-sensitive one said no and it became a second spelling
  `Vol.fast.mokuro`. Now it is left in place, counted, on every host.
- **Deleting a volume deletes only the files its folder lists for it.** It also removed
  `<stem>.mokuro`, `<stem>.webp` and the like as built names, which a disk that folds
  names opens as another file (`STRASSE.mokuro` beside `Straße.cbz`).
- **A volume's cover and `.nocover` marker are written under the WebDAV write lock of
  their name**, as OCR results are: a client writing the cover in another spelling at
  that moment no longer races Bunko into a second spelling or an overwrite.
- **A client's upload that lands while Bunko waits for its write lock stays.** An OCR
  result, the upgrade's swap and edited-main layer, the numbered-OCR clean-up and a
  stale `.nocover` removal decide again under the lock from a fresh folder listing: an
  OCR file the client uploaded meanwhile, in any spelling, is kept and the result is
  discarded (the clean-up replaced it with the numbered copy, and on a case-sensitive
  disk an OCR result was written beside it in a second spelling).
- **A folder holding two spellings of a volume, moved in the cloud, keeps both
  uploaders' records** (the first volume's move deleted the other spelling's record).
- **Layers an earlier beta's upgrade kept are found through the folder listings** at
  start, in any spelling the audit log has, never by opening that spelling (a folder
  respelled since was missed on case-sensitive disks; a hidden one was entered).
- **A case-only rename takes effect on Linux casefold disks** (and between hard links),
  where `rename(2)` between two names of one file does nothing: renaming `kingdom/` to
  `Kingdom/` over WebDAV used to leave the folder as it was while the database and the
  corrections followed the new spelling.
- **A case-fixing MOVE onto a name another entry already holds in another spelling is
  refused (409)** instead of deleting that entry first under `Overwrite: T`.
- **Bunko writes no second spelling of a name.** Covers, `.nocover` markers, OCR
  results, the OCR upgrade and per-account corrections use the spelling the folder
  already lists (`V.WEBP`, `V.MOKURO`), when rule v1 gives that file to the volume;
  where it does not (a hidden archive's file, a layer id in another case), nothing is
  written. A cover Bunko made for an archive that moves goes along only to a name of
  the archive's own, and is removed otherwise. Reading-history device folders are
  reached in any case; the catalog's volume manifest and the admin OCR actions take a
  series or volume in any case, and a series' cover is found in the spelling listed
  (`v.webp` for `V.cbz`). A WebDAV COPY of a folder onto an existing one pairs their
  members in any case: an existing member spelled otherwise receives the copy and
  keeps its spelling. A PUT, an MKCOL, or a COPY or MOVE destination, whose folder
  lists the name only in another spelling answers the same on every host (409
  `case-variant`, MKCOL 405), where a case-insensitive disk wrote over the other
  spelling's file and a case-sensitive one made a second spelling. Two MKCOLs, or an
  MKCOL and a PUT, of two spellings of one new name cannot both succeed. The start-up
  pass that lets JPEG XL volumes get their cover removes the `.nocover` marker in the
  spelling the folder lists, and an OCR failure record stays while its volume is
  listed in any case (`V1.CBZ`), on every host alike.
- **Whether an OCR layer is done is read from the folder listing on every host.** A
  layer file whose id is spelled in another case (`Vol.FAST.mokuro.gz`) counted as the
  `fast` layer on a case-insensitive disk and was OCR'd again on every scan on a
  case-sensitive one or in a cloud library; now it is no layer of the volume and
  nothing is owed for it, everywhere.
- **An uploader keeps control of a volume renamed to another case outside Bunko**
  (the volume, or its series folder, ASCII letters or not), on every host: the upload
  record is matched to the volume through the folder listings. A record whose
  spelling is still listed as an entry of its own (a hidden case variant) never gives
  control of another volume. Deleting or moving such a volume through Bunko takes its
  record along, and overwriting it keeps its first uploader. A new upload is its
  uploader's own: it never takes over a record left behind by a volume deleted
  outside Bunko. `/login/api/me` offers curated publishing for exactly the volumes
  auth then allows.
- **A Depth: infinity listing shows an account's corrections under the series
  folder's listed spelling** after the folder was renamed to another case outside
  Bunko or in the cloud, as a Depth: 1 listing of that folder does.
- **The temporary name of an interrupted case-only rename is hidden** (`.bunko-case-*`):
  no WebDAV listing shows it, so no client deletes it as junk, and the OCR walk does
  not enter it. `doctor` names it with the rename that finishes it.
- **Deleting an account no longer deletes another account's folder** whose name differs
  only in case (possible in databases from before such names were refused), on disks
  that ignore case.
- **OCR failures in a cloud library are remembered.** Bunko keeps a failure record
  only while the volume's archive is still in the library, and looked for it on the
  local disk, where a cloud library's archives never are. Every scan therefore dropped
  every record: a volume in which nothing decodes was offered again, at once, to the
  release that had just failed it, the backoff never grew, and the catalog never marked
  the volume as failing. The archive is now looked for in the cloud library's index.
- **Covers for JPEG XL volumes in a cloud library.** The start-up pass that clears the
  `.nocover` marker of a JPEG XL volume did not reach a cloud library, which keeps those
  records in Bunko's own data rather than as files beside the volumes: a volume of
  `.jxl` pages an earlier 0.8 build had recorded as coverless stayed without a cover.
  The first cover pass now drops those records and makes the covers.
- **Checking a cloud volume's page formats no longer holds up the OCR queue.** Whether a
  processor older than a page format (JPEG XL before 0.7.5) can read a volume is
  decided from the archive's page names. In a cloud library they are now read on a
  helper thread, not by the scheduler itself, which could wait on a download of the
  archive while every other processor waited too; the volume waits for that answer
  before it is offered to such a processor.
- **A new account cannot take an existing name in other letter case.** `ALICE` could
  register beside `alice`; on a Windows or macOS disk, which ignore case, both then
  read and wrote one `users/alice/` folder (progress, reading history, corrections),
  and deleting either account removed it. Registration, invites, `admin add-user`
  and the setup wizard now refuse such a name as taken (a deleted account's name points
  at `restore-user`). Accounts that already differ only in case are left as they are.
- **Joining two spellings of a series leaves no duplicate cover.** In a cloud library,
  Bunko could make a cover for a volume the case merge had just moved into the older
  spelling, before the merge moved the volume's own cover in. The folder then held two
  covers of one name, the admin panel blamed a reader upload, and the emptied folder
  went to the trash only in a second merge. A volume a merge is moving now gets its
  cover after the merge.
- **A cover Bunko makes while a reader renames the volume moves with it.** A reader
  renaming a volume moves its cover first and the archive last. A cover Bunko made in
  between, from the archive still under the old name, stayed there once the archive
  moved, and the reader then refused to rename the series, taking the stray cover for a
  volume it did not have. A cover Bunko made lately now follows its archive: to the new
  name, or removed when the new name has a cover already; a deleted archive takes
  it too. Covers a reader uploaded stay where they are. This works on Windows too, and
  wherever the storage folder is reached through a link (macOS temporary folders
  among them). While the rename is under way Bunko no longer makes a cover for the
  new name, as it often did on Windows: in a cloud library the moved cover was then
  deleted and the same picture uploaded again as a new file. When the new name already
  has a cover Bunko made (the move replaced a volume it had covered, or a rename seen
  in the cloud reached Bunko after it covered the new name), the moved cover takes its
  place, even while that cover is still on its way to the cloud, and a replaced
  volume's cover no longer stays beside the volume moved over it.
- **Deleting or renaming a cloud file while Bunko uploads it waits for the upload.**
  A DELETE of a file Bunko was uploading at that moment (a cover, an OCR result)
  answered at once, and the file came back when the upload finished; a rename was
  applied too late for the upload, and the file landed under its old name. Both now
  wait for that upload, as a move or delete already waits for other uploads (up to 30
  seconds, then "try again shortly"), and then delete or move what it left. A write
  that has not left yet is cancelled at once, as before, and so now is one waiting to
  try again after its check of the cloud failed (it had sent nothing; it used to land
  after the delete).
- **A volume renamed while Bunko makes its cover leaves no stray cover behind.** A
  cover made from an archive that a reader moved away meanwhile (a volume rename, then
  its series') was still written under the old name, beside nothing, and the old
  series folder never emptied. It is now dropped.
- **A series whose last volume was deleted disappears from readers.** Its folder kept
  a `series.json` listing the deleted volumes, so Mokuro Reader kept showing them.
  Bunko now removes that file (its facts are kept for a later upload; in a cloud
  library it goes to the trash, and only while the library is in step: otherwise
  Bunko looks again every minute until it is). A `series.json` placed by hand with
  facts of its own stays.
- **A series' shelf alignment can be reset.** A `series.json` update with
  `"spine_offset": 0` (or `null`) now clears the stored offset, and the compiled
  `series.json` drops it; before, `0` read as "no opinion" and the old offset stayed
  forever. An update without the key still keeps it.
- **The web pages work under a sub-path.** Behind a proxy that serves Bunko at
  `https://example.com/bunko/` (prefix stripped), the home, catalog, login,
  registration, account, queue, admin and setup pages loaded their styles, scripts and
  APIs from the site root and broke. Every page now gets a `<base href>` back to the
  mount root, and its URLs and redirects are relative. The setup session cookie no
  longer names `Path=/setup`. See
  [configuration](docs/configuration.md#under-a-sub-path-httpsexamplecombunko).
- **Catalog links open the volume with its cover.** "Open in reader" passed the cover
  as a bare library path, which the reader fetched from its own site. The cover, the
  archive and the manifest are now absolute URLs under the server's mount, a sub-path
  included.
- **A `.mokuro` or `series.json` saved with a byte-order mark is read.** Mokuro Reader
  accepts OCR files that start with a UTF-8 byte-order mark (some Windows editors add
  one); Bunko took them for unreadable, so it left their pages and characters out of
  `series.json` and could OCR the volume again. They now read like any other, and
  `mokuro_sha256` still covers the bytes as stored, and a library compiled by an earlier
  version counts them at its next scan. A `series.json` sent with one is accepted too.
- **The cloud queue file names a decimal volume's OCR as its own.** A finished
  `Vol 1.5.mokuro` beside `Vol 1.5.cbz` was listed as layer `5` of `Vol 1`.
- **A library reached through a symbolic link gets its OCR follow-ups.** When the path
  to the library folder went through a symlink, a volume uploaded over WebDAV was not
  queued for OCR until the next library scan, and neither the upload's answer nor the
  volume's catalog manifest told Mokuro Reader that OCR was on its way.
- **Mokuro Reader on another site sees what WebDAV's `OPTIONS` answers.** Bunko took
  every `OPTIONS` request from a browser page on another site for a CORS check and
  answered it itself, so the reader's own `OPTIONS` on the library (sent after the
  browser's check) never got WebDAV's `Allow` and `DAV` headers, and could not have
  read `Allow` anyway. Only a request that asks a CORS question is answered that way
  now; the reader's request reaches WebDAV, and `Allow` is readable from the page.
- **A folder's `Allow` lists `PUT` and `MKCOL` for an account that may write there.**
  `OPTIONS` on a folder never listed them, so a client that judges a server by `Allow`
  (Mokuro Reader's check for WebDAV servers other than Bunko) took every account for
  read-only. Accounts that may add files now see `PUT, MKCOL` on every folder of the
  library; `registered` accounts see them on `/mokuro-reader` and their `history`
  folders, and `PUT` alone in series folders (their own corrections). Anonymous and
  processor accounts, files and missing paths answer as before. `Allow` is a hint: what
  a request may actually do is unchanged.
- **The catalog and series pages no longer stall on a large library.** Every 30 seconds,
  and after every change to the library (which during OCR is often), the next catalog or
  series request walked the whole library folder before answering, so opening even a
  small series could take seconds. Requests now answer at once from the last index while
  one walk refreshes it in the background. Right after a start, before the first walk has
  finished, a series page reads only that series' folder.
- **Uploading through Bunko into a cloud library works.** Every WebDAV PUT into a
  Google Drive, OneDrive, MEGA or WebDAV library failed with a server error (500, "this
  store has no local file to open"), so neither Mokuro Reader nor an uploader could add
  a volume or an OCR file through Bunko. The body is now staged on Bunko's disk,
  checked (size, `Content-Digest`, the archive's CRCs) and uploaded before the answer,
  so a 201/204 means the cloud has the file; an uploaded volume is then OCR'd like any
  other. The client's `If-Match` / `If-None-Match: *` now travel with the upload, so a
  file changed or created in the cloud meanwhile is a 412 instead of being
  overwritten. A full cloud account answers 507, and an upload the library cannot take
  right now (see below) a 503 with `Retry-After`, never a 500.
- **A failed upload into a cloud library no longer leaves a staging file behind.** Its
  empty staging file and record survived restarts; a start now also removes any a crash
  left.
- **While Bunko is still claiming a cloud library, it says so.** For about 10 minutes
  after the first connect (on WebDAV; a minute or more elsewhere) Bunko waits to make
  sure no other Bunko manages the library before it writes. Uploads and other changes
  through Bunko in that time are refused with 503 and a `Retry-After` of the time left,
  and the message says this Bunko is still claiming the library and roughly how long is
  left, instead of "another Bunko manages this library". The admin Library tab and
  status show the same.
- **OCR upgrades no longer fail while Bunko is still claiming a cloud library.** OCR
  runs during the claim, and a new OCR file waits in the upload queue until it ends,
  but an upgrade replaces the cloud's current OCR file, which Bunko may only do once
  it holds the library. So in the first minutes after connecting a library with old
  OCR files, every upgrade ran its OCR and then failed with "could not install
  …: No such file or directory": the refused upload had taken the new file with it,
  and the error hid the refusal. Each volume was then recorded as failed and retried
  later. Upgrade jobs, and OCR layers written again over Bunko's own older output, now
  wait until this Bunko holds the library, and the queue page says so, with the time
  left; the other OCR jobs keep running, and the waiting ones start as soon as the
  claim ends. A refused upload no longer takes the file it was given, and should an
  upgrade still meet such a refusal, the real reason is reported and the job goes back
  to the queue instead of failing.
- **Failed WebDAV requests are logged.** A request that ends in a server error (5xx),
  uploads included, is logged with its method, path, user and cause (503s as warnings,
  other failures as errors); before, a failed upload left no trace in the log.
- `library connect --create` no longer asks "Create it?" before creating the folder; it
  prints "Creating mokuro-reader/…".
- **A `mokuro-reader` folder another device makes while Bunko runs is merged too.** In
  a Google Drive or MEGA library, a second `mokuro-reader` folder that appeared while
  Bunko ran went unseen until Bunko restarted: what readers wrote into it stayed out of
  the library, and a reader that leaves the merging to Bunko never merged it either.
  Bunko now takes such a folder in at once (one inside another folder too) and merges
  it like any other duplicate, the library moving into it when it is the older one.
- **A merge a reader made while Bunko was stopped no longer pauses the library.** When
  the reader merged the library into another device's older `mokuro-reader` folder,
  one Bunko had never seen, Bunko restarted as if its folder had been removed and held
  the library for the admin. It now checks the folder the reader kept, and when
  everything its own held is there, drops its emptied folder quietly.
- **Uploads with a stale Unicode name field are accepted.** Some zip tools store a
  second, UTF-8 copy of each member's name (the Info-ZIP Unicode Path field). When that
  copy no longer matched the name, upload verification refused the whole archive as "not
  a readable zip", although the library reads it. A copy that does not match is now
  ignored, as the library's own reader does.
- **Running the tests no longer replaces your own `config.yaml`.** A server built
  without a config file, as most tests build one, saved an admin edit to the default
  config path: on a developer's machine, the config of their own install. One test
  that changes a storage setting left that file pointing at a temporary folder that
  was deleted moments later, so the installed server then started on an empty
  library. Such a server now keeps its settings in memory. If you have run the tests
  on a machine where you also use Bunko, check `storage.base_path` in your config.
- **OCR starts after the backend is installed by hand.** When the server's own
  backend install failed (no network, say) and the pack was then installed from a
  terminal with `mokuro-bunko install-ocr`, as the failure says to, the server's next
  automatic retry found nothing left to install, cleared the failure and stopped
  there: its OCR kept waiting for a backend until the server was restarted. The retry
  now starts the OCR with what is installed.
- **OCR starts at once on a large cloud library.** The OCR queue was filled by one
  walk over the whole library, and on Google Drive, OneDrive or MEGA that walk read
  each volume's zip directory (and, with extra generations, its sidecar) before it
  queued anything: on a library of 700 volumes no OCR started for about 25 minutes
  after connecting it. The walk now hands over each series as soon as it is judged, so
  OCR runs on the first series while the rest is still looked at, and on a cloud
  library it no longer opens an archive only to count its pages (the count comes from
  the library's metadata once that has been read). The benchmark a new generation runs
  first opened every volume of the library to choose its sample pages, a read of each
  on a cloud library; it now opens volumes only until the sample is full.
- **The Storage panel says why uploads are held.** Bunko writes nothing to a cloud
  library before it has read the library's series.json files and claimed the library;
  until then its uploads showed only as HELD. The panel now says what they wait for,
  with how many series.json files are left to read or how long the claim has left.
- **A cloud library keeps one `.mokuro-bunko.json`.** On Google Drive and MEGA, which
  allow two files of one name, a Bunko claiming a library wrote its own marker file
  beside the one another Bunko had left, so the folder collected one per Bunko that
  ever managed it, with different contents. A claim now writes into the marker file
  that is there, as it always did on providers with unique names, and the Bunko that
  holds the library moves any second, stale marker file to the provider's trash.
- **Long names no longer break the queue page's list.** A long series name took the
  whole row, so the volume name beside it stood one character wide and the generation
  label broke into single letters, one row filling the screen; on a phone the page
  scrolled sideways. Names on the queue page are now cut in the middle, so both ends
  stay readable: the series number at the start and the volume number at the end
  (`S012 A Very Long Series… Volume 05`). This applies on every card, in the list
  and on deck. The series name gives way first, the generation label stays whole, and
  the full names show on hover. Failed and skipped rows no longer push a phone's page
  sideways either.

### Known limits
- **Merging duplicate folders on Google Drive can trash files Bunko cannot see.**
  Bunko and Mokuro Reader see only the files made through Mokuro Reader's Google
  project (Drive's `drive.file` access). A duplicate folder that looks empty to them
  can still hold files added through the Drive website; the merge moves it to Drive's
  trash, with those files, where they stay for 30 days. Mokuro Reader's own merge does
  the same.
- **Progress files can stay doubled after a duplicate-folder merge.** A merge keeps
  both copies of `volume-data.json`, `goals.json` and `positions.json`. With a
  `progress_user`, over WebDAV that account sees the newest copy until a reader that
  reads the cloud folder directly writes again and merges them.
- **A merge keeps one copy of a duplicated file.** When a duplicate-folder merge finds
  two copies of a file (an OCR file or a correction included), it keeps the strictly
  newer one and moves the other to the provider's trash, where it can be recovered.
  No `edit-<n>` copy is kept beside it.
- **Changing `progress_user` hands over the cloud's corrections.** No file moves: the
  correction files in the cloud folder become the new account's as they are, the
  previous account's corrections kept on this server (`users/<u>/edits`) are not
  brought into the cloud folder, and correction files without an owner are looked for
  only when Bunko starts.
- **Mokuro Reader tells WebDAV servers apart only by type.** Its protection for
  edited OCR from a server counts every WebDAV server as one provider, so a second
  WebDAV server (another Bunko included) is taken for the first.

## [0.7.12] - 2026-11-10

On Windows, a console window no longer flashes up every few seconds while the app runs.

### Fixed
- **No more console windows flashing on Windows**
  ([#79](https://github.com/Gnathonic/mokuro-bunko/issues/79)). With an NVIDIA card, the
  app (`mokuro-bunko.exe`) ran `nvidia-smi` every few seconds to show GPU load. The app,
  and the server and processor it starts, have no console of their own, so Windows
  opened a console window for each run, and it flashed up on screen. `nvidia-smi` now
  runs without a window. So do the other console programs they start: the hardware
  check's `nvidia-smi`, `whoami` and `icacls` when a processor is paired, the
  `cloudflared` a server starts (its window stayed for as long as the tunnel was up), and
  the new version while an update fetches its files.
- **A processor registers again after an install failure that cleared quickly.** If an
  OCR backend install failed and the failure cleared before the processor looked, the
  processor never registered with the library again until it restarted.
- **Uploads with a stale Unicode name field are accepted.** Some zip tools store a
  second, UTF-8 copy of each member's name (the Info-ZIP Unicode Path field). When that
  copy no longer matched the name, upload verification refused the whole archive as "not
  a readable zip", although the library reads it. A copy that does not match is now
  ignored, as the library's own reader does.

### Changed
- **Archives made on macOS keep their real member names.** Archive Utility writes UTF-8
  names without marking them as UTF-8. Damage reports from upload and processor
  verification now show those names as written instead of as mojibake, and a new cover
  for such an archive is the first image by its real names (covers already made are
  kept).
- **A member that inflates past its declared size is damaged.** Processor verification
  passed such a member when its checksum matched; it now reports it as damaged, as the
  upload check already did.
- **An upload whose zip directory has a malformed extra field is refused as damaged.**
  An extra field that runs past its directory entry used to be ignored at upload. The
  library's own archive reader already refused nearly every such archive.
- **Dependency updates**: zip 9, rcgen 0.14, windows 0.62, windows-sys 0.61.

## [0.7.11] - 2026-11-07

A crafted WebDAV request, OCR file or archive can no longer stop the server, and
processors no longer trust distrusted certificate authorities.

### Security
- **Deeply nested DAV request bodies are refused.** A PROPFIND, PROPPATCH or LOCK body
  nested tens of thousands of elements deep (a few hundred KiB, within the 1 MiB body
  limit) overflowed the stack and stopped the whole server. With anonymous browsing on (the
  default), one request from anyone could do it. Bodies nested deeper than 256 elements
  are now a `400 Bad Request`. Real DAV clients nest a few levels.
- **A deeply nested `.mokuro` file no longer stops the server at startup.** The startup
  sweep of damaged OCR files reads a file serde cannot (one holding `NaN`, which Python
  allows) with a second parser that recursed once per level. An account that can upload
  could put a file there that overflowed the stack and stopped the server at every start
  until it was removed by hand. That parser now refuses nesting deeper than 512, as the
  library's own reader does, and the sweep removes such a file as damaged.
- **A damaged or crafted archive no longer stops OCR.** The OCR page reader trusted an
  archive's own zip64 entry count and record offsets. An archive claiming billions of
  entries, or placing its zip64 records where none can be, made a memory allocation fail,
  which ends the process. The full build runs OCR inside the server, so an account that
  can upload could stop the server whenever OCR reached that volume, and a remote
  processor the same way. Such archives are now refused as damaged, and a page declaring
  more than 256 MiB is skipped like any other unreadable page.
- **Distrusted emSign certificate authorities are no longer trusted.** The bundled root
  store (webpki-roots 1.0.11) drops the emSign root whose intermediate keys were
  compromised, and rustls-webpki 0.103.16 stops accepting distrusted intermediates.
  Processors check the library's certificate against these roots by
  default and sign in with their account password, so before this release someone on the
  network path could have posed as the library. If your processors connect over networks
  you don't trust, change their account passwords after updating.
- **Dependency updates**: rustls 0.23.46, tokio 1.54.1, zstd 0.13.4 (zstd-safe 7.4.0,
  zstd-sys 2.1.2).
- **Docker image**: the runtime image installs Debian's security updates (it had a zlib
  with two fixed CVEs).

## [0.7.10] - 2026-11-07

Covers uploaded with a volume are kept again; the catalog shows a changed cover at once.

### Fixed
- **Uploaded covers are kept.** 0.7.9 made a cover again whenever it was older than its
  archive. A client uploads a volume's cover before the archive, so every uploaded cover
  is older than its archive, and 0.7.9 would have replaced them all with made ones. The
  rule is gone: as in 0.7.8, an archive with a cover or a `.nocover` marker beside it is
  not covered again. Replacing a volume means deleting it, which deletes its cover and
  marker too, so the new archive is covered as any new one.
- **Catalog covers are revalidated** (from 0.7.9). The catalog served covers as fresh for
  an hour with nothing to check them against, so a changed cover stayed old for up to an
  hour and was then downloaded again in full. Covers now carry an `ETag` and
  `Last-Modified` with `Cache-Control: no-cache`: a changed cover shows at once, and an
  unchanged one costs a `304`.

## [0.7.9] - 2026-11-07

Withdrawn before publishing: it would have replaced uploaded covers (see 0.7.10).

## [0.7.8] - 2026-11-05

Reading history and positions.json are kept per account, as in 0.8: Mokuro Reader
syncs its reading history and opens volumes where another device stopped.

### Added
- **positions.json is kept per account.** Mokuro Reader's position index (the newest
  page per volume) joins volume-data.json, profiles.json and goals.json, so it syncs
  per account instead of into the shared library. `/login/api/me` lists these files as
  `per_user_files`, signed in or not, and a reader uses a per-account file only once the
  server lists it.
- **Reading history is kept per account.** Mokuro Reader's history files
  (`/mokuro-reader/history/<device>/<file>`) are each account's own, stored under
  `users/<name>/history/` and never shown to anyone else. Any account that can save
  progress, `registered` included, creates its `history` and device folders and writes
  its files there; a file is limited to 16 MiB and an account's history to 256 MiB.
  History files are never moved, copied or locked, and saving progress or history no
  longer drops the cached library listing. `/login/api/me` lists `history/` among the
  `per_user_files`.
- **`history` is a reserved series name.** `/mokuro-reader/history` is each account's
  reading history now, so a series folder named exactly `history` at the library root
  can no longer be reached; the server logs a warning at startup with the rename to
  make, and the library scan skips it (`History/` stays an ordinary series).
- **`/login/api/me` reports the server's `version`** (signed in or not), and lists
  `history/` in `per_user_files`. Mokuro Reader turns reading-history sync on for
  mokuro-bunko from this release.

## [0.7.7] - 2026-11-05

A volume is offered only to machines whose release reads its pages, the catalog says
when a volume's OCR keeps failing, and a failure of the volume itself is no longer
retried every hour forever.

### Changed
- **Failures of the volume itself are parked.** A volume whose archive has no page that
  can be decoded, or does not open as a zip, failed the same way every hour, forever.
  It now waits until something could change the outcome: its archive is replaced, the
  library runs another release, a machine of a release that has not tried it connects
  (and only that machine is offered it; each record lists the releases that tried it in
  `tried_by`), or an admin retries it. A failure recorded by an older server is tried
  once more after the update. A machine's trouble (out of memory, a timeout, a lost
  connection or download) keeps the hourly cap; an error nothing recognizes backs off
  further from the 7th attempt: 6 hours, a day, then a week.
- The queue page says "no decodable pages" or "damaged archive", "waits for a new
  archive or release", for a parked volume instead of "failed — will retry".

### Added
- **Retry failed volumes.** The admin panel's OCR section has a "Retry failed volumes"
  button (`POST /api/ocr/failures/retry`, optionally `{"volume": "<series>/<volume>.cbz"}`):
  the failure records go and those volumes are tried again at once.
- **"OCR failed" in the catalog.** A volume whose OCR has a live failure record shows
  an "OCR failed" badge instead of "OCR pending", with the kind of failure as its hover
  text: "This volume has no pages that could be decoded.", "The archive is damaged or
  is not a valid zip file.", or "OCR failed; it will be tried again later." The text
  names the kind of failure only, never the error itself (which can name a
  processor's paths or settings). A replaced archive clears it. The series API adds
  `ocr_failed` and `ocr_failure` to such a volume only; every other entry is unchanged.

### Fixed
- **Volumes a processor's release cannot read.** The library handed a volume to any
  processor, whatever release it ran. A processor older than 0.7.5 was given volumes of
  JPEG XL pages; it failed each with "no page images found", and the failure held the
  volume back an hour for every machine, so a library whose fastest processors were
  older kept a volume failing while a machine that could read it stood idle. The
  library now judges each processor by the version it registered with
  (`bunko_proto::PAGE_FORMATS_SINCE`: JPEG XL from 0.7.5) and offers it only volumes
  its release reads. The earliest-finish walk and the warm-session handoff no longer
  leave a volume to a machine that cannot read it, and a volume no connected machine
  can read waits for one, unrecorded, instead of failing. This server's own OCR reads
  everything. Only a processor older than some page format costs a look into the
  volume's zip directory, kept while the archive is unchanged.
- **The benchmark sample keeps to pages every release reads.** Every machine
  benchmarks with the same sample, which could hold JPEG XL pages a processor older
  than 0.7.5 cannot read. It now takes volumes of other formats first, and a library of
  JPEG XL volumes only still benchmarks with them.

## [0.7.6] - 2026-11-05

Processors that have both a libtorch pack and the Vulkan pack update themselves again.

### Fixed
- **Automatic updates of a processor with two OCR backend packs.** A processor with a
  libtorch pack (cu130, rocm7.1 or cpu) and the Vulkan pack beside it could not update
  itself. During the update the new release lists the installed packs, which all belong
  to the old release. It read each pack's kind through its own release check, which every
  one of them fails, so it judged them by folder name: the Vulkan pack passed for a
  libtorch one and sorted first. The update staged the Vulkan pack instead of the
  libtorch one, stopped on "no compiled hayai-nova package for cpu (cpu)", and tried
  again every 10 minutes, so the processor stayed on its old release. A pack's kind now
  comes from its manifest whatever its release, so the update brings the libtorch pack
  along, and the Vulkan pack of the new release follows at the restart, as at any start.
  The fix is in the release being installed, so a processor stuck this way updates to
  0.7.6 by itself once its library runs 0.7.6.

## [0.7.5] - 2026-11-04

Volumes of JPEG XL pages get OCR and covers.

### Added
- **JPEG XL pages.** A volume whose pages are `.jxl` is now read like any other:
  the OCR reads its pages and the server makes its cover. That covers bare codestreams
  and containers, lossless and lossy, and JPEGs transcoded to JPEG XL. Until now
  the catalog counted `.jxl` images as pages but the OCR did not, so every OCR attempt
  failed with "no page images found". The volume kept its "OCR pending" badge and was retried every hour,
  and a volume without a cover of its own got a `.nocover` marker. Pages decode with jxl-rs (`jxl` 0.8, BSD-3-Clause), the decoder Chromium
  and Firefox ship. Lossless and transcoded pages read the same text as their source
  images. A processor needs 0.7.5 to read these volumes; with automatic updates on,
  it follows the library.
- **JPEG XL decodes stay within the decode budget.** Before decoding, the headers of
  the image and every frame are read, and a file whose decoder buffers would exceed
  the budget is refused like any oversized image. A decoder that panics on a broken
  image now fails only that page or cover.

### Fixed
- **Covers for JPEG XL volumes an older server gave up on.** On start, the server
  removes the `.nocover` marker of every archive that holds a `.jxl` image, so the
  next scan makes its cover.

### Changed
- The minimum supported Rust is 1.89 (jxl-rs needs it).

## [0.7.4] - 2026-11-02

OCR sessions no longer leak their model's weights, so a GPU processor keeps reading on
the GPU instead of filling its memory and falling back to the CPU.

### Fixed
- **Every libtorch OCR session leaked its model's weights.** The packages bind the
  shared weights files in place (AOTInductor user-managed constants), and AOTInductor
  takes a reference to each bound weight that it never gives back, so closing a
  session freed the recognizer but not its weights: about 280 MB of VRAM per
  hayai-nova bf16 session, 1.5 GB per paddle-manga fp16 one, and the fp32 weights in
  RAM per CPU session. A processor on a 24 GB GPU filled it in about 80 sessions
  and from then on read every volume on the CPU ("CUDA out of memory ... falling back
  to the CPU"). The weights' memory is now freed when the recognizer is, and a
  processor's memory stays flat across sessions. Needs the new backend pack
  (`libbunko_torch`); `examples/torch_reload` in `bunko-engines` reproduces it.

## [0.7.3] - 2026-10-12

Background work can no longer make the web server stop answering.

### Fixed
- **A burst of background work hung every request.** Turning on the generation
  upgrade on a large library swapped in a matching layer for every volume that had
  one, from inside the census walk; each swap queued a recompile of its series, each
  recompile walked the whole library, and they all waited in the same blocking-thread
  queue every request uses to check its login, in arrival order. On a large library
  the backlog could grow faster than it drained, and the server answered nothing, a
  static 404 included, until it was restarted.
  Requests and background work are now kept apart:
  - **Requests check their login without a blocking thread when they can**:
    anonymous requests and recently verified Basic logins are decided at once; only
    a password or token check (bcrypt, the database) waits for one. The public OCR
    status (`/catalog/api/ocr-status`) reads what the scheduler publishes about once
    a second instead of asking it.
  - **One metadata thread compiles series**, batching every series that changed since
    its last pass into one library walk and one `catalog.json` write, at most one
    batch every 2 s (a fifth of the debounce). A burst of changes costs a few walks
    instead of one per series.
  - **Background work has a runtime of its own** (two threads and a bounded blocking
    pool): metadata timers, PROPFIND cache refreshes, thumbnails, the community
    fetcher, OCR control and update checks. PROPFIND refreshes also have their own
    generation slots, so they never hold the ones a reader's listing needs.
  - **The generation upgrade's walk only reads.** Volumes with a matching layer are
    recorded during the walk and swapped in afterwards by one job, one volume at a
    time (about 20 a second); the admin panel's upgrade census shows its progress
    (`direct`).
  - **The library index is walked by one reader at a time.** While a walk runs, other
    readers (`/api/health`, `/api/stats`) get the previous result at once instead of
    each walking the library or waiting for a walk a busy background job began. A
    change made during a walk no longer gets lost (the walk's result was marked
    current).

  Measured on 3,000 series × 3 volumes with every volume upgradable, under 30
  polling readers: 0.7.1 left static 404s, `/api/health` and PROPFIND unanswered for
  15 s at a time over the first two and a half minutes (71 threads); 0.7.3 answered
  all of them throughout, the slowest in 0.2 s (18 threads), while it upgraded the
  library.

## [0.7.2] - 2026-10-12

A hotfix for 0.7.1.

### Fixed
- **The tray now restarts into an updated program.** An automatic update restarted the
  server and processor into the new version but left the tray running the old one
  (its menu kept showing the old version). The tray now notices when its program file
  is replaced by a newer version, asks the instances it runs to pause after their
  current volume, stops them once idle, restarts itself and starts them again, which
  takes a few seconds. It never interrupts a volume being read or a download, and
  lifts only the pause it set. Trays from before 0.7.2 still need one restart by hand.
- **Vulkan crash detection on Windows and macOS.** A Vulkan runtime that crashed its
  process was demoted at the next start only on Linux; on Windows and macOS only after
  15 minutes, so a quick restart could crash on it again. The process check now works
  on every platform.

## [0.7.1] - 2026-10-12

GPU OCR for graphics cards no compiled libtorch package covers, through Vulkan.

### Added
- **The Vulkan route.** A second, download-on-demand backend pack (`vulkan`, about
  18 MB) carries two runtimes for hayai-nova and paddle-manga: **ncnn** (Vulkan, with
  its own matrix and attention kernels) and **WebGPU** (ONNX Runtime over Dawn: Vulkan
  on Linux, Direct3D 12 on Windows). Both keep the decode loop and KV cache on the GPU
  and read fp32 text identical to the libtorch fp32 reference. This brings GPU OCR to
  AMD cards without a ROCm package (Polaris RX 400/500, Vega, RX 5000 on Linux), AMD and
  Intel GPUs on Windows, and any GPU when asked for.
- **Every backend is a benchmark candidate.** With the defaults, each GPU's candidates
  are libtorch (where its pack covers the card), ncnn and WebGPU, with the CPU as the
  floor; the machine's benchmark measures them and the fastest is used per GPU and
  engine. `ocr.backend: vulkan` pins the Vulkan runtimes and `ocr.vulkan_backends`
  orders them.
- **Self-test before use.** A runtime reads 16 synthetic golden crops on each GPU and
  must return the reference text exactly; one that fails, does not load or does not
  fit the GPU's memory is skipped there with its reason, and the next one serves.
  Verdicts are cached and re-checked when the runtime, pack, driver, GPU or models
  change. A runtime that crashes is demoted on that GPU at the next start; one that
  fails mid-volume hands the same read to the next.
- **Exceptions where a runtime measurably offers nothing:** on NVIDIA GPUs the CUDA
  pack drives, ncnn and WebGPU are fallback-only (0.40–0.53x of CUDA): not benchmarked,
  and no Vulkan models are fetched unless CUDA fails. WebGPU is fallback-only for
  paddle-manga on AMD, behind ncnn.
- `install-ocr` installs the Vulkan pack beside the libtorch pack where a GPU can use
  it, including Windows machines with AMD or Intel graphics; `--variant vulkan`
  installs it alone. Its models are a separate release (`vulkan-models-v1`), fetched
  per runtime and engine as they are first needed.
- `doctor` checks "Vulkan runtimes" (loader, driver, each runtime × engine per GPU:
  candidate, fallback-only or skipped with the reason); admin → This server shows the
  same as "GPU runtimes".

### Known issues
- No Polaris (gfx803) card has run 0.7.1: the kernels assume no wavefront size and check
  themselves at load, and a runtime that fails its self-test is skipped, but speed and
  correctness there are unmeasured.
- paddle-manga needs about 4.6 GiB of free GPU memory on ncnn and 7 GB on WebGPU; on
  smaller cards it reads on the CPU (hayai-nova fits 4 GB cards).
- WebGPU drives one GPU per machine (the system's high-performance adapter); machines
  with several GPUs are untested on both runtimes.
- AMD and Intel GPUs on Windows have not been tested on real hardware.

## [0.7.0] - 2026-10-11

A rewrite in Rust, as a drop-in over 0.5.2 and 0.5.3 storage (same `config.yaml`,
`mokuro.db` and library tree, same reader-facing APIs) and at parity with 0.5.3's
features. See [docs/MIGRATING-0.7.md](docs/MIGRATING-0.7.md).

This section compares 0.7.0 with 0.5.3. The 0.7.0-beta entries below it list what
changed from one pre-release to the next; all of it is in 0.7.0.

### Added
- One native `mokuro-bunko` program: no Python, uv or venvs. With no arguments it
  starts the app: in a desktop session the tray, headless what is set up (`serve`,
  `processor serve` or both), or `setup` in a terminal when nothing is. On Windows
  `mokuro-bunko.exe` is the app (no console window) and `mokuro-bunko-cli.exe` the
  same program for terminals.
- Lite and full builds. Lite is the server only and runs in 1 GB of RAM (about
  16 MiB idle in Docker); full adds local OCR, the `processor` command and the
  desktop tray.
- OCR recognizers on libtorch, the same torch 0.5.2 used, from compiled model
  packages: `install-ocr` installs a *backend pack* for the hardware it finds —
  NVIDIA CUDA (Turing or newer, Linux and Windows), AMD ROCm (RX 6000/7000/9000,
  Linux) or the CPU (all platforms). The pack is checked against the signed
  `release.json`, and its `pack.json` pins every file, NVIDIA's CUDA libraries
  included; the model packages are checked against sha256 values built into the
  program.
- **The OCR backend installs in the background; serving never waits for it.** `serve`
  and `processor serve` start at once and, when local OCR is on and an enabled
  generation needs the libtorch backend that is missing, run the same detection and
  install as `install-ocr --if-needed` meanwhile, on any system. The progress is in the
  log, the admin panel, the dashboard, the tray and `/control/status`; the server's
  local OCR starts by itself when it is done, and a processor takes work once its
  backend is ready. A failed install is a problem with a Retry button, retried after
  5, 15 and 60 minutes. A new server installs nothing before its first-run setup;
  `MOKURO_OCR_AUTO_INSTALL=false` means never by itself (the missing backend is then a
  problem with an Install button). `install-ocr` stays a foreground command.
- Four downloads per release: `mokuro-bunko-<ver>-windows.zip` (x86_64, with a portable
  mode), `-macos.dmg` (Apple silicon, a drag-to-Applications disk image),
  `-linux-x64.tar.gz` (glibc 2.28+) and `-linux-arm64-server.tar.gz` (a static server;
  OCR from a processor), plus the Docker images `:latest` (local OCR; the backend for
  the container's GPU is downloaded once it serves) and `:latest-lite` (amd64 + arm64).
  The release notes start with a table linking each one. `:beta` / `:beta-lite` follow
  every release, beta or stable.
- `scripts/install.sh` and `scripts/install.ps1` install a release, checking the
  archive's sha256 against `release.json`. install.sh also checks its ed25519
  signature when OpenSSL 3 is available (without it, it warns, or fails with
  `--require-signature`); install.ps1 relies on HTTPS to GitHub. mokuro-bunko itself
  checks the signature when it updates.
- One-click updates: the admin panel's Updates card checks for new releases and,
  on self-managed installs (a release archive, the disk image, `install.ps1`, or
  `install.sh` run as a user), installs them (ed25519-signed `release.json`,
  sha256-checked archive). Elsewhere it reports the new release and says how to
  update (re-run install.sh, pull the image, or use the package manager). Also
  `mokuro-bunko update check|apply`, and `update.*` settings. `update.channel`
  defaults to `auto`: a pre-release install (a beta or release candidate) follows
  later pre-releases, a stable install only stable releases; `stable` or
  `prerelease` pins it.
- Processor protocol v3: one WebSocket per processor plus streamed result
  uploads, replacing 0.5's long-lived chunked streams.
- `mokuro-bunko models list|download|verify` and `mokuro-bunko healthcheck`.
- A processor needs no checkout or Python: `processor setup` and `processor serve` come
  with the binary, and `processor service` also installs a launchd agent on macOS.
- `server.threads` and `server.cache_mb` settings.
- Generation upgrade (`ocr.upgrade`, off by default) replaces old primary OCR
  with the current primary generation's output. The old file is not kept (extra OCR
  beside the primary is what non-primary generations are for); a volume a person
  edited is skipped unless an admin forces it, and a short archive is never
  regenerated.
- **One web interface for a library server**, the same locally, from another
  computer and in Docker. Its first-run page (`/setup`) is the setup wizard: the
  admin account, who may join, remote access (Cloudflare tunnel, Dynamic DNS, HTTPS,
  other web apps) and OCR on this machine (on by default when a usable GPU is found;
  Auto, CPU or the GPU found). Answers the environment fixes are shown, not asked.
  Finishing signs the admin in and opens the admin panel, whose new **This server**
  tab covers the machine: OCR on or off, the hardware, the backend in use and the
  preference (`ocr.backend`), Install / Reinstall / Remove with live progress, the
  engines' models, diagnostics (`doctor`) and the server log. Installs come only from
  the signed release or the `ocr-offline` folder next to the program.
- First-run setup from another computer (Docker, a NAS): while no admin exists the
  server prints a one-time **setup code** in its log at every start (`First run:
  create the admin account at http://…/setup (setup code: XXXXX-XXXXX)`). `/setup`
  opened from another address asks for it (five tries per address, one more every
  12 s; a flood of wrong codes replaces it with a new one in the log rather than
  locking the owner out); scripts may send it as `X-Setup-Code`. Localhost needs no
  code. The code lives in memory only and dies once an admin exists. Every setup
  route answers only while no admin exists, and HTTPS certificate files can be named
  only from the server itself. 0.5 allowed setup from localhost only.
- The desktop app keeps what is local (`mokuro-bunko` with no arguments on a desktop,
  or `mokuro-bunko gui`): a chooser (**Library server**: pick the folder, the tray
  starts the server on a free port and the browser moves to its `/setup`;
  **Processor**: the pairing page: library address, login, connection test, name,
  OCR choices), then the processor's own status and settings pages. Every running
  server and processor serves these pages on 127.0.0.1 only, behind a per-run token.
  `docs/rust-port/GUI-COVERAGE.md` gives every command-line option its place (the
  admin panel, these pages or the tray) or says why it is CLI-only; a test checks it.
- The running version is shown at the foot of the admin panel, on the local
  processor pages and as the tray menu's first line.
- Pause OCR on a processor or on the server's own OCR: after the running volume,
  now, or until a time; the pause survives restarts. Pausing now hands the claimed
  volumes straight back to the queue without counting a failure, and the admin
  panel's processor list shows who is paused until when.
- A processor downloads ahead of work only the models of the engines its library
  runs: the library names them when the processor registers, and the processor fetches
  the models of an engine the library enables later at its next registration. Any
  engine's models are still fetched when a session first needs them.
- `install-ocr`, `doctor` and `models` take `--processor` to act on the
  processor's storage (picked automatically on a processor-only machine), and a
  processor also uses a backend pack installed for the library on the same machine.
- A tray icon for Windows, macOS and Linux (`mokuro-bunko tray`, and what
  `mokuro-bunko` with no arguments runs on a desktop): what the server or processor
  is doing (volume, pages, rate), statistics, pause after this volume / now / for an
  hour / until tomorrow, resume, Open admin panel, Open processor, Open library, and
  a Start at login checkbox. It starts the server or processor `tray.json` lists,
  restarts it if it crashes, and its Quit stops what it started (an instance it does
  not manage, a system service, keeps running). It is part of the full build (the
  app `mokuro-bunko.exe` on Windows, the `Mokuro Bunko` app on macOS, a `.desktop`
  entry on Linux, where it needs no GTK or AppIndicator library); the lite build and
  the Docker images have none.
- Opt-in automatic updates. `update.auto: true` (config, the admin panel's Updates
  card) installs a newer release on the channel by itself: new OCR work is
  held, the running volumes and uploads finish, the release is fetched and checked
  as one unit — the program, its OCR backend pack for the installed variant and its
  models — before anything is switched, then the server restarts (exec under the
  tray, a service or a terminal; exit 75 under the Windows tray or `run.bat`). If the
  new release's pack does not load after the switch, program and pack roll back
  together. A processor with `processor.auto_update: true` (`processor setup
  --auto-update`, the processor's pairing and settings pages) follows its library:
  when the library reports a newer version it finishes its running volume, installs
  exactly that release, restarts and reconnects; it never downgrades. Self-managed
  installs only: Docker, package-manager and root `install.sh` installs are told how
  to update instead (the admin panel shows that line in place of the checkbox, and a
  saved `update.auto: true` is ignored there); a processor there finishes its
  volumes, then its install is refused with a `fail` problem and retried later.
  `/control/status` has an `update` block,
  the tray shows "Updating to X…" / "Updated to X", and anything that needs the
  owner (a driver, disk space, a bad signature, a rollback, a library older than its
  processor, a changed GPU) raises a `fail` problem the tray flags and announces
  once with a desktop notification.
- Processor protocol v3 additions: `version_mismatch` in the registration reply
  and the `update_status` event; the admin panel's processor list shows both.
- `update.public_key` (config file only, logged loudly) for fork and test releases.

### Changed
- Library paths are case-insensitive, as on Windows and as in 0.5.3: `kingdom/` reaches
  `Kingdom/`, an upload spelled in another case lands in the existing folder, renaming
  a folder or file to fix its case works (0.5.2 refused it as locked), and the catalog
  keeps one row per series folder, so case-variant folders that already exist no longer
  hide each other.
- A backend pack belongs to exactly one release: the program refuses a pack from
  another release ("the backend pack is from mokuro-bunko A, this is B: run
  install-ocr"), and `doctor`, `/control/status` and the tray name the pack as
  "<variant> for <release>". The admin panel's Update button and `update apply`
  install the release's pack and models together with the program.
- OCR engines are `hayai-nova` (the new default primary), `paddle-manga` and
  `ppocr-manga`, all Apache-2.0. A fresh config has one `hayai-nova` primary row.
  At fp32 their text is identical to 0.5.2's; default speed is above a tuned 0.5.2
  on every GPU tested (e.g. RTX 4090 13.9 vs 10.5 pages/s, RX 6900 XT 4.35 vs 2.75).
- The CPU's compiled model packages no longer carry their own copy of the weights:
  like the GPU packages they use the engine's shared weights files. hayai-nova on the
  CPU downloads 0.57 GB in fp32 (was 0.79 GB) and 0.29 GB in bf16 (was 0.40 GB), uses
  about 200 MB less memory, and reads the same text at the same speed.
  paddle-manga's CPU packages use its fp32 GPU packages' 3.6 GB of weights
  instead of 4.65 GB each of their own (and about 1.3 GB less memory, same text,
  same speed). The compiled-models release shrinks
  from 25.6 GB to 8.96 GB.
- Where the CPU is picked for paddle-manga, the processor's OCR pages and the admin
  panel's pools table say it is slow there (about 40 s a page on 16 threads) and that
  hayai-nova is the CPU engine of choice.
- OCR backends and models are downloaded on demand, after hardware detection and
  by the owner's preference, never baked into a release:
  - The full Docker image carries no backend pack and no model. Once it serves, the
    server (or `processor serve`) installs them in the background as on any system
    (above): it detects the GPU the container was given (NVIDIA through the container
    toolkit, AMD through `/dev/kfd` + `/dev/dri`, a host GPU not passed in does not
    count), applies `ocr.backend`, downloads the matching pack into `/data/backends`
    and the enabled engines' models into `/data/models`, and does nothing on later
    starts. A new GPU gets its pack (the replaced one is removed).
    `MOKURO_OCR_AUTO_INSTALL=false` turns it off; 0.5.2's `OCR_AUTO_INSTALL=false` is
    ignored, as it never stopped 0.5.2 from installing. The entrypoint installs
    nothing before the server, so it answers within seconds of the first start (the
    health check's start period is 30 s).
  - AMD GPUs work in Docker (`--device /dev/kfd --device /dev/dri`); the server keeps
    the device nodes' groups when it drops to `PUID:PGID`.
  - `:latest-cuda` / `:<ver>-cuda` is a second tag of the full image (the 0.7 CUDA
    image with its pack built in is gone). Templates written for the 0.5.2 CUDA
    image keep their volumes and variables but name the locally built
    `mokuro-bunko:unraid-cuda`: change their Repository to
    `ghcr.io/gnathonic/mokuro-bunko:latest` (or `:latest-cuda`).
    `BAKE_PACK=1` (`PACK_VARIANT=cpu|cu130|rocm7.1`, default `cpu`) builds a backend
    pack into a self-built image. The models are not included: a host without
    internet needs a populated `/data/models`.
  - `install-ocr` without `--variant` installs the pack `ocr.backend` asks for on
    this hardware: `cpu` stays on the CPU with a GPU present, `cuda`/`rocm` fall back
    to `cpu` with a hint when that GPU is not usable; `--variant auto` is the hardware
    alone. `doctor` judges the installed pack the same way. Model downloads follow
    the enabled generations: a library that only enables hayai-nova never fetches
    paddle-manga.
  - The macOS disk image does not bundle the OCR backend and models: the server
    (after its setup's OCR step) or the processor downloads them in the background,
    as on the other platforms (`make-dmg.sh --bundle-ocr <dir>` still builds an
    offline image).
- `ocr.backend` is `auto`, `cuda`, `rocm`, `cpu` or `skip`. Automatic precision
  picks bf16 only where the hardware runs it natively (NVIDIA Ampere and newer,
  AMD RDNA3/4); RDNA2 and the CPU run fp32. On RDNA2 (RX 6000) that is a change:
  0.5.2 ran hayai-nova there in emulated bf16 by default, which was slower.
- RX 6600/6700-class cards (gfx1031/1032) get `HSA_OVERRIDE_GFX_VERSION=10.3.0`
  automatically, as in 0.5.2.
- Old configs are migrated at load: a `mokuro` row is retired (kept, disabled),
  rows on removed detectors move to `ppocr-manga`, and a `hayai-nova` primary is
  added when none is left. Existing `.mokuro` files are kept and served.
- The licence is MPL-2.0 everywhere, including the image labels (0.5 images said MIT).
- nginx download offload is off by default. `MOKURO_NGINX_ACCEL=1` turns it on in
  the full image when the container starts as root (the default); the lite images
  have no nginx and ignore it. The in-image nginx passes WebSockets for `/_processor/`.
- Request threads are gone: the server is async, `MOKURO_THREADS` is no longer read.
- Memory: the server streams downloads and uploads from and to disk, and caches
  are byte-bounded (`server.cache_mb`); OCR uses less RAM than 0.5.2 on every
  platform measured.
- The admin panel's users list is newest first with a fixed order for accounts
  created in the same second (the newer one first); 0.5 left those in whatever order
  SQLite returned them.

### Removed
- The `mokuro` engine (manga-ocr and its GPL detector).
- The `ctd`, `animetext` and `rtdetr` detectors.
- Python packaging: the PyPI package, zipapp, `uv` portable zip, `setup-windows.ps1`
  source install (it forwards to `install.ps1`), `docs/make_volume.py`.
- Python OCR environments and `MOKURO_BUNKO_OCR_ENV`, `MOKURO_BUNKO_OCR_ENGINES_ENV`,
  `MOKURO_BUNKO_MOKURO_SPEC`, `MOKURO_PPOCR_THREADS` and `MOKURO_EFT_TRACE`.
- `processor install` and the install step of `processor setup`.
- Protocol v2: 0.5.2 processors cannot connect to a 0.7 library, nor the reverse.
- OCR on arm64 Linux (that platform gets the lite build; OCR from a remote x86_64
  processor).
- Intel Mac builds: there is no macOS x86_64 download, and install.sh fails there.
  The full Docker image (linux/amd64, with OCR) runs on them.

### Fixed
- WebDAV `MOVE`/`COPY` between a reader's own files and library files, of a file
  onto a folder, and of the library root used to delete data and answer 201;
  they are now refused (403, or 409 for a file/folder mismatch). `DELETE` of the
  library root is refused too.
- `If-Modified-Since` with an equal date answers 304 instead of 200.
- `config set`, `cors-add/-remove`, `ssl enable/disable` and the `dyndns` commands no
  longer write `MOKURO_*` overrides into `config.yaml` (Docker's `MOKURO_STORAGE=/data`
  or the nginx backend port used to be saved).
- The server shuts down gracefully on SIGTERM (`docker stop`, systemd), not only on
  Ctrl+C, also while OCR is running; 0.5.2 was simply killed.
- Removing a folder over WebDAV no longer forgets upload ownership of other
  folders whose names matched by `_` or case.
- Invites with an unreadable expiry are treated as expired instead of causing a 500,
  and an invite and its audit row are written together.
- The failed-login limiter's table is bounded in size.
- `ocr.backend: rocm` drives the AMD GPU again: pre-release 0.7 builds read it as
  WebGPU (an ONNX Runtime provider releases do not have), which left the GPU unused.
- A processor's result for a volume whose name holds `? : * " < > |` or is a Windows
  device name (`CON`) is accepted again: 0.7.0-beta.1 refused it, so such volumes
  never got OCR from a processor. A processor holds the finished file under a fixed
  name, so a Windows processor can read them too, and the library logs every result
  it refuses.
- `/api/health`'s `ocr.pending` counts the volumes without a primary sidecar again,
  as in 0.5 (0.7.0-beta.1 counted the waiting jobs); the job count is the new
  `ocr.queued_jobs`.
- The admin panel's generations list shows a retired `mokuro` primary's sidecar as
  `<Volume>.mokuro` (it read `<Volume>.mokuro.mokuro`) and counts its files, and the
  volume totals count series volumes as 0.5.3 did, not loose archives at the library
  root.
- Archives with an upper-case extension (`Vol 1.CBZ`) get a cover and OCR; 0.5 and
  0.7.0-beta.1 listed them in the catalog but their library walks skipped them.
- `doctor` no longer asks for `install-ocr` and a model download when
  `ocr.local_processing` is off (one INFO line instead), and checks only the models
  of the engines the enabled generations use.
- `models verify` accepts an unpacked libtorch model package (its archive was checked
  before the unpack and its stamp names the manifest's sha256) instead of failing
  with "Is a directory", as 0.7.0-beta.1 did after every `install-ocr`.
- At start the server no longer logs "OCR is waiting for hardware" while its own OCR
  is still coming up, and prints each config migration warning once, not twice.

### Known issues
- On a Mac (Apple silicon, CPU OCR) hayai-nova runs about 3–4% slower than 0.5.2
  (0.497 vs 0.516 pages/s on an M2 Pro, consistent across runs); its text matches
  the reference exactly, where 0.5.2's differed on arm64.
- Windows packs are not yet tested on a machine without the VC++ runtime installed
  (they ship it app-local).

## [0.7.0-beta.6] - 2026-10-11

A pre-release of 0.7.0.

### Changed
- **A processor downloads only the models its library uses.** The library names the
  engines of its enabled generations when a processor registers (`RegisterReply.engines`);
  the processor keeps the list (`library-engines.json` in its storage) and its install,
  `models download` and automatic updates fetch those engines' models, not every
  engine's (paddle-manga alone is 3.4 GB). When the library enables another engine, the
  processor fetches its models in the background at its next registration. Before the
  first registration, or with an older library, it fetches PP-OCR's only; any engine's
  models are still fetched when a session first needs them.

### Fixed
- **Big model files download on slow links.** A download had 120 seconds for the
  whole file, so the 1.8 GB paddle-manga weights failed below about 10 MB/s and the
  install (or automatic update) failed with them. Each request now gets 120 seconds and
  the next one asks for the rest (`Range`), so the file finishes at any speed; a
  download fails only when four requests in a row add nothing.
- **An OCR install whose models failed finishes on its retry.** The pack was in place,
  so the automatic retry found nothing to do and the missing models stayed missing.
  The install now leaves `backends/.models-incomplete` when its models do not all
  download, and `install-ocr --if-needed` (the background installer's retry) fetches
  them while it is there.
- **A processor tells the library what it can run after its install changes.** It
  registered again only when an install it had registered beside finished. An install
  started later (from the dashboard, or a retry) or a failure that cleared now
  registers it again too, so engines whose models arrived are offered work.

## [0.7.0-beta.5] - 2026-10-10

A pre-release of 0.7.0.

### Fixed
- **This server → Engines and models tells the truth about the models folder.** Each
  engine's row counts what it needs on this machine: the models-v1 files and the
  compiled package (graphs and shared weights) for the device and precision it runs at
  ("bf16 · linux-cuda-sm_80 on gpu:0"), present out of needed, and bytes on disk. An
  engine not in use says what enabling it would download (from the manifest). The
  total line is the folder's size (as `du --apparent-size`), every file counted once:
  what the engines in use need, files of engines not in use, files nothing needs, and
  the rest (checksum stamps). The OCR backend's own size (and the part NVIDIA's CUDA
  wheels added) is on the OCR backend card. `models list` prints the same plan, and
  `models download` / `doctor` share its planning code, so they cannot disagree.
- **"Install updates automatically" is honest in Docker and package-managed
  installs.** They cannot update themselves, so the admin panel shows one line instead
  of the checkbox ("Runs in Docker: update by pulling the new image", with the image
  when known; a managed install names its manager), `GET /_admin/api/update` says
  `auto_supported: false` (and `manual_update`), a saved `update.auto: true` is ignored
  without an error, and a newer release is reported as available, not as a failure
  (no problem, no tray warning).
- **Big WebDAV listings arrive whole.** At some listing sizes a `PROPFIND` of a large
  folder or of the whole library lost up to 4 KiB at its end: the plain answer came out
  shorter than its Content-Length and the gzip one did not decode. Rare (a few listings
  in a thousand), but the same listing compresses the same way every time, so a client
  kept getting the broken one until the folder changed.
- **A processor installing its OCR backend says so, like a server.** Its dashboard
  showed "Idle — waiting for volumes" and the problem "Run 'mokuro-bunko install-ocr
  --processor'" for up to two minutes while the background install was already
  running (its problems check ran before the install started). Now no such problem
  shows while the install runs, and a server or processor with nothing to read until
  its backend is in place reads **Installing OCR backend** (`/control/status` `state:
  "installing"`; the dashboard's state, the tray's status line with the percent).
- **AMD GPUs: no crash when the temporary folder is unusable.** When `TMPDIR` (or
  `TMP`/`TEMP`, or `/tmp` with none set) names a folder that is missing or read-only,
  the ROCm runtime cannot build its copy kernels and crashed the process (SIGSEGV) at
  its first GPU copy -- the first-run benchmark took the server down at every start.
  The backend now checks that folder before the ROCm runtime starts and, when it is
  unusable, points `TMPDIR` at `/tmp`, `/var/tmp` or a `.tmp` folder beside the backend
  pack, with a warning in the log and `doctor`. With no usable folder at all the GPU
  stays off (OCR on the CPU) and the log says why.

## [0.7.0-beta.4] - 2026-10-09

A pre-release of 0.7.0.

### Added
- **The OCR backend installs in the background; getting up and serving never waits
  for it.** `serve` and `processor serve` start at once and, when local OCR is on and an
  enabled generation needs the libtorch backend that is missing (any OS, not only
  Docker), run the same detection and install as `install-ocr --if-needed` in the
  background. The progress (stage, percent, bytes, pack) is in the log, the admin panel
  (Settings → OCR → Processors), the dashboard, the tray and `/control/status`
  (`install`). The server's local OCR starts by itself when it is done; a processor
  registers at once as not available (reason `installing`; the library's list shows
  "installing OCR backend: NN%") and takes work once its backend is ready. A failed
  install is a problem ("needs you", tray "!") with a Retry button, retried after 5, 15
  and 60 minutes. `MOKURO_OCR_AUTO_INSTALL=false` still means never (the missing backend
  is then a problem with an Install button). One install at a time per backends
  directory; an interrupted one resumes its downloads at the next start. `install-ocr`
  stays a foreground command for scripts.
- **One web interface for a library server, the same locally, remotely and in Docker.**
  The server's own first-run page (`/setup`) is the setup wizard: the admin account,
  who may join, remote access (Cloudflare tunnel, Dynamic DNS, HTTPS, other web apps)
  and **OCR on this machine** (on by default when a usable GPU is found; Auto, CPU or
  the GPU found). Finishing signs the admin in and opens the admin panel, where the
  OCR backend's background install shows its progress. Answers the environment fixes
  (`MOKURO_REGISTRATION_MODE`, `MOKURO_SSL_ENABLED`, `MOKURO_OCR_BACKEND`) are shown, not
  asked. Before setup, a new server does not start installing OCR by itself. Every
  setup route, its reads included, answers only while no admin exists and only to
  localhost or a holder of the setup code; HTTPS certificate files can be named only
  from the server itself.
- The admin panel's new **This server** tab: OCR on this machine, the hardware, the
  backend in use ("rocm7.1 for 0.7.0-beta.4"), the backend preference (`ocr.backend`:
  Auto, CPU or the GPU found; a switch installs what is missing, and restarts the
  server when another backend is already loaded), Install / Reinstall / Remove with
  live progress, the engines' models (download, verify, details), diagnostics
  (`doctor`) and the server log. Admin only, behind the panel's CSRF checks; installs
  come only from the signed release or the `ocr-offline` folder next to the program (no
  folder from a page); one install at a time and a short cooldown between actions.
- The running version is shown at the foot of the admin panel, on the local processor
  pages and as the tray menu's first (greyed) line.
- First-run setup from another computer (Docker, a NAS): while no admin exists the
  server prints a one-time **setup code** in its log at every start (`First run:
  create the admin account at http://…/setup (setup code: XXXXX-XXXXX)`). `/setup`
  opened from another address asks for it (an HTML page; five tries per address,
  one more every 12 s; after 30 wrong codes within a minute from everyone the code is
  replaced and the new one logged, so a flood never locks the owner out), then shows
  the wizard; scripts may send it as `X-Setup-Code`.
  Localhost still needs no code. The code lives in memory only and dies once an admin
  exists. 0.5 allowed setup from localhost only.

### Changed
- The desktop app is only what is local. With nothing set up, `mokuro-bunko` opens a
  chooser: **Library server** (pick the folder; the tray starts the server on a free
  port and the browser moves to its `/setup`) or **Processor** (the local pairing page:
  library address, login, connection test, name, sessions, automatic updates; then
  its own status and settings pages). The tray menu: status, pause, Statistics, Open
  admin panel, Open processor, Open library, Start at login, Quit. Removed: the
  desktop server setup and server settings pages, the "Start with the machine" step,
  the Start-up settings page and installing services from a page (the tray's "Start at
  login" checkbox replaces them; `processor service --install` stays a command). The
  login page now returns to the page that sent you there.
- The full Docker image's entrypoint no longer runs `install-ocr --if-needed` before
  the server: the server answers within seconds of the first start (health check start
  period 30 s instead of 20 min).
- Docker images: Publish also moves `beta` / `beta-lite` (every release, beta or
  stable). The Unraid templates and compose files of the 0.7 branch default to them (no
  `latest*` exists before 0.7.0) and the templates' `<TemplateURL>` points at the `0.7`
  branch (`main` still has the 0.5 templates); both go back to `latest` / `main` with
  0.7.0.
- **Generation upgrade (`ocr.upgrade`) replaces the old primary file; it no longer
  keeps it as a layer.** beta.3 kept the replaced `<Volume>.mokuro` beside the new one
  as `<Volume>.<old-name>.mokuro` (usually `<Volume>.mokuro.mokuro`); now the new file
  replaces it outright, atomically, and the old bytes are gone. Every gate stays: a
  volume a person edited is skipped (an admin can force one), a short archive is never
  regenerated. A direct replace removes the layer it copied when that layer is
  byte-identical and no enabled generation writes it. The audit event
  `ocr_sidecar_upgraded` says `replaced: true` (no `kept_as`). The admin panel's
  per-volume Revert and `POST /_admin/api/ocr/upgrade/<volume>/revert` are gone (410):
  with no kept layer there is nothing to revert to. Extra OCR beside the primary is
  what non-primary generations are for.
- The layers beta.3's upgrade kept (stamped `ocr_engine.upgraded_from_primary: true`)
  are removed, with their saved originals under `<storage>/.upgrade-originals/`, at
  startup (the ones its audit names) and at the next census, once the volume's bare
  file is the upgraded output. One log line per file. A layer without that stamp (a
  person's, another generation's, what a forced upgrade kept of an edit) is never
  touched.
- The setup token of the earlier 0.7 betas (`<storage>/.setup-token`,
  `/setup?token=`, `MOKURO_SETUP_TOKEN`) is gone: its file is deleted at startup and
  the setup code replaces it. A remote setup API call without a code is answered with
  how to get one ("…see the server log for the setup code").

### Fixed
- A library server set up without its OCR backend (beta.3's wizard had OCR install as
  a separate card) ran with ppocr-manga only and said so in one INFO line: a missing
  backend for an enabled generation is now installed in the background, or shown as a
  problem everywhere.
- The tray's Quit did not stop a server the setup wizard had just started (it was the
  wizard's child, and the tray treated it as someone else's): what the wizard starts is
  handed to a running tray (tray.json, picked up live; an instance started for the tray
  is adopted), so Quit stops it; an instance the tray does not manage (a system service)
  still keeps running, and Quit says so.
- A failed libtorch backend load was remembered for the life of the process; a backend
  installed later is now picked up without a restart.
- Generation upgrade marked every volume uploaded together with its existing `.mokuro`
  "skipped (edited)": adding a volume's OCR file counted as a hand edit. Only changing
  an existing one does now (a WebDAV overwrite with different bytes, a revert, or a file
  newer than its provenance row). A PUT that re-sends a `.mokuro` byte for byte (a
  backup, a re-upload) leaves the file, its mtime and its provenance alone and is
  audited as an `edit` with `"unchanged": true`, which is not an edit either. Volumes
  flagged before are judged again at the next start.
- The admin panel's pools table said a stage left on Auto runs on the CPU ("Auto →
  CPU") whatever the machine had, so after a GPU backend was installed it kept saying
  the engine would use the CPU while volumes were read on the card. Auto now reads as
  the device it resolves to (this server's first card while its OCR runs, a processor's
  own first card in its table), as soon as the backend is loaded; the copies box of an
  engine on a card says "auto" rather than 1 (a fast card on a large host runs two).
- A benchmark run by hand on this server was saved for the admin panel only, so the
  scheduler benchmarked the same row again before its first volume. It is now this
  server's benchmark of the row (its rate; the pools stay as set), and one benchmark
  per engine and machine is enough.
- After a failed OCR backend install the server started its OCR anyway and logged
  "Starting this server's OCR: its OCR backend is installed". With no backend in place
  it now waits (the failure shows with a Retry, and the automatic retries go on) and
  starts once an install succeeds; a failed install never restarts OCR that runs.

## [0.7.0-beta.3] - 2026-10-09

A pre-release of 0.7.0.

### Changed
- Four downloads per release, named for people: `mokuro-bunko-<ver>-windows.zip`,
  `-macos.dmg` (Apple silicon), `-linux-x64.tar.gz`, `-linux-arm64-server.tar.gz`
  (the server; OCR from a processor), plus the Docker images. The notes start with a
  table linking each one. No lite Windows/macOS download, no Intel macOS build, no
  static x64 Linux tarball (the lite Docker image stays). OCR backend packs are
  `mokuro-bunko-backend-<ver>-<platform>-<variant>.tar.zst`; the per-file `.sha256`
  files are gone (`SHA256SUMS` and the signed `release.json` cover everything).
- One program: the tray is `mokuro-bunko tray`, and `mokuro-bunko` with no arguments
  starts the app (on a desktop the tray, the first time with the setup wizard;
  headless what is set up, or `setup`). On Linux the tray needs no GTK or AppIndicator
  library (`doctor` checks for a tray host; GNOME needs the AppIndicator extension).
  On Windows `mokuro-bunko.exe` is the app (no console window) and
  `mokuro-bunko-cli.exe` the same program for terminals. On macOS opening the app runs it.
- The macOS updater installs from the disk image, and the app is sealed (ad hoc) when
  built and again after an update: `codesign --verify` passes before and after.

### Fixed
- An automatic update's download progress reaches the log as it happens.
- A server with automatic updates off logs "X is available" once per version.

## [0.7.0-beta.2] - 2026-10-09

A pre-release of 0.7.0: an
install of 0.7.0-beta.1 finds it on the pre-release channel and can update to
it. Fixes `models verify` after `install-ocr` (see 0.7.0, Fixed).

## [0.5.3] - 2026-10-06

### Changed
- Library paths are case-insensitive, as on Windows: `kingdom/` reaches `Kingdom/`.

### Fixed
- Uploads spelled in another case land in the existing folder, not a new one.
- The catalog lists every series folder; case-variant folders no longer hide each other.
- Renaming a folder or file to fix its case works (it was refused as locked).
- A case-fixing rename on a Windows or macOS server no longer deletes the folder.

## [0.5.2] - 2026-10-01

### Added
- `series.json` volumes carry `mokuro_sha256`, so readers re-download changed OCR.

### Changed
- Uploaders may replace only files of their own volumes, not others' or untracked ones.
- Generation name `updated-ocr` is reserved for readers.

### Fixed
- A re-OCR'd volume keeps its `volume_uuid`, so read progress stays attached.
- Uploaders can edit and delete their own series with non-ASCII titles.
- Uploaders can delete the OCR layer files of their own volumes.
- Volume files are revalidated, so readers never install stale cached OCR.
- An expired token on the volume manifest gets a Bearer challenge, not Basic.

## [0.5.1] - 2026-09-30

### Added
- Bearer tokens: sign in once with `POST /login/api/token`, then send the token.
- The web pages and processors use tokens; passwords are no longer stored.

### Changed
- PP-OCRv6 manga models updated to v0.2, run at the authors' best settings.
- Queue status and queue file list the next 100 waiting volumes; totals stay whole.

### Fixed
- Queue page, queue file and claims share one library walk; large queues load fast.
- OCR settings page no longer stalls on large libraries; volume counts fill in.

## [0.5.0] - 2026-09-29

### Added
- OCR on other machines: `mokuro-bunko processor` logs in and runs the queue.
- `processor` account role for OCR machines, granted only by an admin.
- `processor setup` checks the account, writes processor.yaml, installs and starts it.
- `processor service`: a systemd user unit, or a Windows Startup entry.
- `admin restore-user` brings back a deleted account.
- AMD GPUs need no system ROCm; unbuilt RDNA cards run as their family's target.
- Each volume goes to the machine predicted to finish it first.
- `MOKURO_EFT_TRACE=1` logs which machine gets which volume, and why.
- `ocr.local_processing: false` leaves all OCR to remote processors.
- OCR generations: an ordered list of named OCR recipes, one layer each.
- `hayai-nova` and `paddle-manga` engines, stronger on display text and sound effects.
- `ppocr-manga` engine reads text lines, including scanned novel pages, on CPU.
- Text detectors for the new engines: `ppocr-manga`, opt-in GPL `ctd`.
- Per-generation pools: stage widths and devices.
- Per-generation precision mode (accuracy, balanced, speed, or one format) for every machine.
- Benchmark and tune a generation on your own pages, from the admin panel.
- New generations are benchmarked automatically on each machine (`ocr.autobench`).
- `ocr.concurrency` OCRs several volumes at once.
- `ocr.sessions` keeps OCR models loaded between volumes.
- Queue page: one card per machine, and `queue.display` detail levels.
- Queue page shows a finishing time for every pending volume.
- Admin panel: generations editor, Processors card and per-row congestion history.
- Extra OCR layers record their engine, detector and pinned model commits.
- Every OCR sidecar records which machine wrote it; results are audited.
- Admin audit log: search, filters, paging; reading-progress sync hidden by default.
- OCR settings saved in the admin panel apply without a restart.
- `auto` backend rebuilds a CPU-only OCR environment when a GPU is available.
- Catalog read links carry a volume manifest listing its OCR, layers and cover.
- Archives uploaded over WebDAV join the OCR queue at once, not at the next poll.
- Manifests and `.cbz` PUT replies say when pending OCR should be done.
- Every WebDAV upload answers a verdict: verified and stored, or why not.
- Uploads may carry `Content-Digest`, telling damage in transit from a damaged file.
- `/mokuro-reader/.mokuro-queue.json`: the whole OCR queue, per volume, with ETAs.

### Changed
- mokuro runs from the optimized fork and stays loaded; output unchanged.
- `ocr.backend: skip` now means no OCR on this machine, not none anywhere.
- OCR queue goes round-robin across series in reading order, not upload date.
- Volumes missing pages get only their primary OCR layer.
- Queue page shows raw errors, log paths and machine names to admins only.
- `GET /queue/api/status` is grouped by machine; `current` and `pending_ocr` are gone.
- A failed GPU install is retried once without pip's cache; a CPU fallback warns loudly.
- Python 3.11 or newer is required; tested on 3.11 through 3.14.
- Unraid image: Ubuntu 24.04 and Python 3.12; its OCR environment is rebuilt.

### Fixed
- A cut-short upload of a sidecar or JSON file is refused, not stored short.
- OCR of a volume deleted or replaced mid-run no longer leaves a stray sidecar.
- Benchmarks taken at a precision a machine no longer runs are re-measured.
- Benchmarks sample interior pages of a few volumes, not every volume's cover.
- A volume's OCR time no longer includes the previous volume's tail.
- A processor no longer re-registers when a session the library ended reports late.
- A cancel or benchmark pre-empt that lands before an OCR process starts is no longer lost.
- OCR retry backoff no longer freezes the queue after many failures.
- Sidecars for names with brackets like [Author] now import.
- Same-named volumes in different series no longer overwrite each other's OCR log.
- A stray `goals.json` in the shared folder no longer breaks the library listing.
- Windows consoles on legacy code pages no longer crash commands.
- Cancelling a running benchmark no longer reports it as failed.
- Audit log pages stay fast on SQLite 3.53 and newer.
- A mokuro-only server runs served mokuro without an engines environment.
- Large libraries no longer stall OCR sessions between pages.
- The queue page rescans large libraries less often.

### Security
- Catalog folder names can no longer run script in the page.
- Proxy headers are trusted only from this machine or `trusted_proxies`.
- Uploaded archives that inflate far beyond their size are refused.
- A machine name belongs to the processor account that first used it.
- Processors ignore library ids that are not plain ids.

## [0.3.6] - 2026-09-02

### Fixed
- **goals.json is now a per-user file.** It joins volume-data.json and profiles.json, so mokuro-reader's reading goals sync per account instead of into the shared library.

## [0.3.5] - 2026-08-29

### Added
- **Incomplete volumes are counted and surfaced.** Each `series.json` volume entry now carries `matched_page_count`: how many of the pages its `.mokuro` references actually exist inside the `.cbz`. Matching is a port of the reader's own `matchImagesToPages` — exact path, then stem (an extension changed since OCR), then the whole-volume positional fallback for archives whose images were renamed — so the server and the reader agree on which pages are missing. The field is omitted, never zeroed, when the match could not be determined (an unreadable archive, or a sidecar that names no images at all); an unreadable archive is also left out of the entry cache so it is re-checked next pass instead of being remembered as broken.
- **The catalog shows missing pages.** Volume cards badge how many pages are absent, series cards badge how many volumes are incomplete, and a "Missing pages" filter above the grid narrows the library to just those series. The filter appears only when the library actually has damage.

### Changed
- **Archive contents are read the way the reader reads them.** An archive's images are now listed with the reader's own filters — OS junk (`__MACOSX`, `._` forks, `Thumbs.db`, backup files) and the volume's embedded cover sidecar are excluded, and `.avif`/`.jxl` join the recognised image types. Page counts for image-only volumes shift accordingly, in the direction of what a reader would actually display.

## [0.3.4] - 2026-08-29

### Fixed
- **Renames over HTTPS always failed with 502.** The internal nginx overwrote the front proxy's `X-Forwarded-Proto: https` with its own plain-http scheme, so wsgidav's MOVE/COPY destination check ("source and destination must have the same scheme") rejected every rename arriving through a TLS-terminating edge — deterministically, since the deployment's first day. The header now passes through, falling back to the local scheme only for direct connections.

## [0.3.3] - 2026-08-29

### Fixed
- **Long metadata passes no longer starve the whole server.** A full compile pass held the metadata lock for minutes on a cold library; every incoming `series.json` update parked on it, the worker thread pool jammed, and every request — renames, covers, even OPTIONS — failed at the proxy with 502 until the pass ended (observed live as failing renames and silently dropped link/title edits). The pass now takes the lock per series with an explicit fair handoff, full passes stay mutually exclusive, and an update that still cannot get the lock within 10s is answered `503 Retry-After` instead of pinning a thread. Shutdown aborts a running pass between series instead of waiting out the crawl.

## [0.3.2] - 2026-08-29

### Changed
- **JSON metadata is gzip-compressed for transport.** `catalog.json` and `series.json` downloads shrink ~10x; the reader refreshes the catalog on every listing by design, so this applies to every refresh. Archives and images are untouched.

## [0.3.1] - 2026-08-29

### Added
- **Instant enrichment on link.** A metadata update that introduces or changes a series' AniList/MAL id fetches its rating, tags and genres within seconds, instead of waiting for the hourly sweep (which remains the refresh and catch-all).

## [0.3.0] - 2026-08-28

### Added
- **Catalog page overhaul.** Series cards can render display titles as a language progression — Native (native → romaji → english → folder), English (english → romaji → native → folder), or plain folder names (default: Native) — with the user's series tag appended to alt-title renders ("よつばと！ (HD Scan)"). Sort by A–Z, Newest (latest archive mtime), Wordiest (characters per page), or Rating; filter by genre chips; search matches every title variant, tag and genre. Grid controls hide inside a series view, and backing out restores search, filter and scroll position.
- **Community enrichment from AniList/MAL.** A background fetcher fills ratings, tags and genres for every series whose client-submitted facts carry an external id: AniList primary (batched GraphQL, no key needed), Jikan for MAL-only links, scores normalized to one 0–100 scale, refreshed weekly. `catalog.enrich_community` (default `true`) switches it off.
- **Materialized catalog database.** Each series' render-ready row (folder, cover, volume count, latest archive mtime, page/character totals) is kept in a `catalog_series` table, upserted by the same passes that compile metadata and re-synced by a 6-hour periodic full pass. The catalog listing is now a single database read — no filesystem walk on the request path.
- **Volume uploads trigger recompilation.** Client uploads of volume files (`.cbz`, `.mokuro`, covers) schedule a per-series recompile through the filesystem watcher, so `series.json` and `catalog.json` follow uploads within seconds instead of waiting for a quiet window. Both debounces are capped so a sustained upload stream can no longer starve compilation. Metadata passes log `[METADATA]` fire/done lines.
- **Crawler opt-out.** Every response carries `X-Robots-Tag: noindex, nofollow`, and `/robots.txt` (served outside auth) disallows all compliant crawlers.
- **Server-side compilation of the reader's metadata files.** mokuro-bunko now compiles `<Series>/series.json` (v2: series facts plus an index of the series' volumes — uuid, title, page and character counts, mokuro version, spine width, archive size, freshness stamps, shelf offsets) and a root `catalog.json` (name/mapping/search data for every series folder) from the library's own `.mokuro` and `.cbz` files. Both are regenerated when the library changes and served with accurate size/mtime, so clients can cache them; a rebuild that changes nothing rewrites nothing. Character counts are computed with the reader's own counting rules, and volumes with no OCR sidecar are indexed as image-only with the uuid the reader derives for them.
- **Metadata updates from accounts that cannot write to the library.** A `series.json` PUT is treated as an update REQUEST: the facts fields are validated, merged newest-stamp-wins against the server's store (a factless payload never clears a link unless it is strictly newer — an explicit unlink), and both files are regenerated. Shelf offsets ride along as index data and never move the facts stamp. Repeating an identical update is a no-op, so a client can retry safely.
- **Cover sidecars are generated even when OCR is disabled** (`backend: skip`), since the reader now installs them onto volumes it has not downloaded.
- **Freshness stamps on each volume entry.** `series.json` volume entries optionally carry `mokuro_size`/`mokuro_modified` and `cover_size`/`cover_modified` — integer byte sizes and integer epoch seconds from a plain `stat()` of the `.mokuro` sidecar and the cover `.webp`, omitted (not `null`) when either doesn't exist. Clients use these to detect a stale local copy without downloading anything: a size mismatch, or a strictly newer `_modified` than what they have stored, means re-fetch.
- **`/login/api/me` reports metadata write scope.** `permissions.metadata` is `all`, `owned` (with an `ownedSeries` list), or `none`, so the reader can show only the series.json edits an account may actually submit.

### Fixed
- **Metadata updates for non-ASCII series titles were always rejected.** PEP 3333 delivers `PATH_INFO` latin-1-encoded and wsgidav re-encodes it only inside the DAV app, beneath the interception middleware — which parsed the mojibake spelling, failed folder resolution, and answered 400 for every Japanese-titled `series.json` PUT (observed: 102 rejections in one upload session, with clients retrying up to 23 times per series). The middleware now applies the same re-encode to its own copy of the path.
- **Sidecar uploads no longer create volume ownership.** A cover/mokuro PUT onto an untracked volume (legacy content, or anything predating ownership tracking) used to insert an ownership row — a blind sidecar backfill could hand an uploader edit and delete rights over series they never made. Ownership now comes only from uploading the archive.
- **Catalog listing payload cut ~40×.** The root listing no longer nests every volume of every series (~3 MB of JSON at 1,000-series scale that the grid never rendered) and JSON API responses gzip when the client accepts it.

### Changed
- Compiled metadata files are owned by the server: `catalog.json` cannot be written by any account, and neither compiled file can be deleted, moved or copied. Rejections are ordinary 403s — a client that treats metadata writes as best-effort keeps full read/write access to everything else.
- **Cache-Control on cover and page image responses.** Image GETs now send `Cache-Control: private, max-age=86400`, letting browsers cache them instead of re-fetching on every page turn; `series.json`/`catalog.json` keep `no-store`.

## [0.2.0] - 2026-07-11

### Fixed
- **Fresh OCR installs were broken (transformers 5.x).** `install-ocr` installed `transformers` unpinned; 5.x cannot instantiate manga-ocr's tokenizer, so a brand-new install silently produced thumbnails but never `.mokuro` files. `install_mokuro()` now installs `mokuro "transformers>=4.25,<5" sentencepiece`, and every install ends with an in-env smoke test (`verify_installation()`: imports torch/transformers/sentencepiece/manga-ocr/mokuro, checks the version pin, reports CUDA availability) so a broken environment fails loudly at install time. Existing broken envs: `mokuro-bunko install-ocr --force`.
- **Silent per-volume OCR failures.** mokuro exits 0 even when a volume fails, and its output was piped to DEVNULL — failures were invisible and retried every poll interval forever. Now: mokuro's combined output is captured to `<storage>/logs/ocr/<volume>.log`; exit-0 failures are detected from mokuro's own `Processed successfully: N/M` summary; a short error reason is extracted from the log (final traceback line / loguru ERROR / "No module named"); failures are persisted to `<storage>/.ocr-failures.json` with attempt counts and retried with exponential backoff (poll×4^attempts, capped at 1h). Replacing a failed `.cbz` (newer mtime) resets its record.
- Repo now ships `.python-version` (3.12) so `uv sync` always provisions a CUDA-compatible interpreter (CUDA wheels are unavailable on Python ≥3.13; the installer refuses CUDA there).
- shiv binary dep lists: added missing `click` to `scripts/build-binary.sh` and `Pillow` to both build-binary.sh and the release workflow.

### Added
- **`mokuro-bunko doctor`** — diagnostics command printing a PASS/WARN/FAIL table with fix hints: Python version, config/storage writability, NVIDIA driver, OCR env + full stack smoke test, disk space, port availability, failed-volume count. Exit 1 on FAIL (scriptable).
- **Windows one-command installer** (`scripts/setup-windows.ps1`): `irm .../setup-windows.ps1 | iex` downloads the source (no git needed), installs uv, syncs, installs OCR (GPU auto-detected), runs doctor, creates a start script + desktop shortcut, starts the server and opens the browser to the first-run wizard. PowerShell 5.1 compatible, no admin, idempotent, transcript in `%TEMP%\mokuro-bunko-setup.log`.
- **Portable Windows edition** (`scripts/build-portable.ps1` → `dist/mokuro-bunko-portable-windows-x64.zip`): extract anywhere and double-click `run.bat`; bundled uv.exe bootstraps Python + OCR into the folder on first run. All state (runtime, models, config, library, logs) stays inside the folder — move by copying, uninstall by deleting. Includes `doctor.bat` and a plain-English README.txt.
- **Persistent logging.** Rotating server log at `<storage>/logs/server.log` (the `logging` module is now actually configured; previously watcher.py's log calls were dropped and nothing was persisted). OCR worker/installer output goes through loggers instead of bare prints.
- **Queue page shows failures.** New "Failed" section listing each failing volume with its error, attempt count, and log path; failed volumes no longer masquerade as "pending". `/queue/api/status` gains a `failed` array.
- `/api/health` gains an `ocr` section: backend, worker liveness (heartbeat file), pending and failed counts.
- `docs/troubleshooting.md`; README quick-start rewritten around the new install paths.

## [0.1.8] - 2026-07-08

### Fixed
- **Sporadic `502 Bad Gateway` on WebDAV renames (and other requests) under the nginx X-Accel download offload.** With `MOKURO_NGINX_ACCEL=1`, `MokuroFileResource` served every library download (`.mokuro`/`.webp`/`.cbz`) with an empty body and *dropped* the `Content-Length` header. WsgiDAV force-closes any keep-alive response that has a body-bearing status but no `Content-Length` (`wsgidav_app.py` `_start_response_wrapper`), so every single library GET tore down its upstream connection — logged as `Missing required Content-Length header in 200-response: closing connection` (thousands per hour). That churn poisoned nginx's `keepalive` upstream pool, and a reused-then-closed socket surfaced to the reader as a sporadic `502` on unrelated requests such as volume renames. The offload response now sends `Content-Length: 0` (the Python body genuinely is empty; nginx overrides it with the real file size when it serves the file), keeping the upstream connection reusable. Verified against a real nginx + cheroot harness: the full file is served whether upstream sends `Content-Length: 0`, the real size, or none.

## [0.1.6] - 2026-06-29

### Fixed
- **CORS broken on nginx-offloaded library downloads (regression from 0.1.5).** Two independent faults in the in-container nginx both surfaced as `Access-Control-Allow-Origin`-missing errors in the reader:
  - **Missing CORS on every successful download.** nginx does not carry the upstream (Python) response headers onto the file it serves via the `X-Accel-Redirect` internal redirect, so the `Access-Control-Allow-Origin` that `CorsMiddleware` set was dropped and *every* `200`/`206` library download failed the browser's cross-origin check. CORS is now re-attached on the internal library location (reflecting the request `Origin`; only shared, anonymously-served library files reach that location, so reflection exposes nothing and avoids duplicating Python's allowlist in nginx).
  - **CORS-less `503` under load.** The internal nginx also throttled requests per-IP (`limit_req`/`limit_conn`); the reader's normal burst of concurrent thumbnail GETs tripped the limit, and nginx returned the `503` *itself* — before the request reached Python — with no CORS header. Removed the per-IP throttle: abuse control belongs to the front proxy, and X-Accel-Redirect already keeps downloads off Python's thread pool (the thread-exhaustion the limit was meant to prevent).
  - As a safety net, errors nginx generates itself (e.g. backend down/timeout) now route through a CORS-bearing error handler, so a real failure surfaces to the reader as a readable `503` instead of an opaque cross-origin block. Responses on the `location /` proxy path are untouched and keep Python's own CORS header (no duplication).

## [0.1.5] - 2026-06-29

### Added
- **nginx X-Accel-Redirect download offload.** When `MOKURO_NGINX_ACCEL=1`, library file downloads are served by nginx via `sendfile()` instead of holding a cheroot worker thread for the whole transfer — the main driver of 503 / thread-pool exhaustion under download load (cf. 0.1.1 watchdog). `MokuroFileResource` emits `X-Accel-Redirect` for GETs of library files (the redirect path is confined to the library root and URL-encoded), returns an empty body, drops `Content-Length`, and delegates `Range` handling to nginx; the internal nginx location is aliased to the library root only and marked `internal`. Enabled by default in the generic Docker image (`deploy/Dockerfile`). On the Unraid image it is **opt-in**: set `MOKURO_NGINX_ACCEL=1` and nginx fronts the public port while Python moves to `MOKURO_BACKEND_PORT` (default 8081). Cheroot thread count is now configurable via `MOKURO_THREADS` (default 50).

### Changed
- **Simplified mokuro OCR invocation.** Dropped the redundant `--output-dir` flag (mokuro writes sidecars next to the input regardless) and removed the now-dead compatibility-fallback retry path. Raised the finalizing-phase timeout from 180s to 900s so large volumes are no longer killed during mokuro's finalize step.

## [0.1.4] - 2026-06-11

### Fixed
- **Silent anonymous downgrade on non-UTF-8 Basic auth.** Legacy clients (browser `btoa`, the npm `base-64` package) encode `username:password` as Latin-1 bytes; such headers failed UTF-8 decoding and were silently served as anonymous read-only — users with non-ASCII passwords could browse but never sync or upload, with no error. Any present-but-undecodable `Authorization` header (Latin-1 bytes, invalid base64, missing colon) now returns 401 with a `charset="UTF-8"` challenge. Credentials must be UTF-8 encoded (mokuro-reader ≥1.6.2 complies); requests without any `Authorization` header remain anonymous as before.
- `WWW-Authenticate` challenges now advertise `charset="UTF-8"` (RFC 7617) so compliant clients encode credentials as UTF-8.
- Login, account, and setup pages now build Basic-auth strings with a UTF-8-safe encoder instead of bare `btoa`.

### Added
- `/login/api/me` identity endpoint extended: reports `authenticated` (boolean, present in every response) and a `permissions` object (`canWriteProgress`, `canAddFiles`, `canModifyDelete`); returns `200` with `authenticated: false` for credential-less requests instead of 401, and is rate-limited against credential stuffing. Existing `username`/`role`/`created_at` keys are preserved.

## [0.1.2] - 2026-03-09

### Added
- WebDAV MOVE/COPY support for files and folders in the library
- Rename files and folders directly from WebDAV clients (e.g. mokuro-reader)
- OCR sidecar files (.mokuro, .mokuro.gz, .webp, .nocover) are moved alongside renamed CBZ volumes
- Folder moves are atomic with recursive volume upload tracking updates
- Audit logging for move and copy operations

## [0.1.1] - 2026-02-28

### Fixed
- **503 Service Unavailable on Windows.** Cheroot worker threads can die from unhandled Windows socket errors ([cheroot#375](https://github.com/cherrypy/cheroot/issues/375), [cheroot#710](https://github.com/cherrypy/cheroot/issues/710)), eventually leaving zero threads to process requests. Added a thread pool watchdog that detects dead threads and replaces them, plus a resilient serve loop that recovers from the interrupt flag a dying thread sets.
- **Windows compatibility.** `os.rename()` replaced with `os.replace()` for atomic file moves (Windows fails if the destination exists). `os.umask()`/`os.chmod()` guarded on Windows where they have no effect on NTFS.
- **SQLite concurrency.** Enabled WAL journal mode, `busy_timeout`, and longer connection timeout to prevent database locking under concurrent access.

### Added
- Audit logging for account self-deletion
- Soft-delete users (sets status to `deleted` instead of removing the row, preserving audit trail and upload ownership records)
- 30-day audit log retention with automatic pruning
- Debug request logging (set `MOKURO_DEBUG=1` to log every request with thread name, method, path, status code, and timing)

## [0.1.0] - 2026-02-25

- Initial release
