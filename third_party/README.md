# Our own copies of other people's code

## `libsqlite3-sys`

The crate that rusqlite takes SQLite from: version 0.37.0, with SQLite 3.51.3. The workspace's
`[patch.crates-io]` (in the top `Cargo.toml`) puts this copy in the place of the one on
crates.io. The crate is MIT-licensed (`libsqlite3-sys/LICENSE`), SQLite is in the public domain.

**It is the published crate with one patch, `sqlite-wal-guard.patch`, and nothing else.** Two
things are left out: `sqlcipher/` (another library, never built here) and the crate's own
`Cargo.lock`. To check that:

    third_party/check-sqlite.sh

It downloads the crate from crates.io, compares its SHA-256 with the one in the script (the
one `Cargo.lock` had while the crate came from there), applies the patch and compares every
file. CI runs it.

Never edit a file in `libsqlite3-sys/` without the patch, and do not format it.

### What the patch does

SQLite maps the index of a WAL database (the `-shm` file) into memory. When the system cannot
read or store a page of such a file, there is no error code to look at, but a signal (Unix) or
an exception (Windows). On Windows SQLite catches it and the statement ends with
`SQLITE_IOERR_IN_PAGE` (8714). The patch does the same on Linux:

- **The guard.** `SEH_TRY` and `SEH_EXCEPT`, which SQLite already has around everything that
  touches the index, become `sigsetjmp` and its way back. The SIGBUS handler, set when the
  first WAL database is opened, acts only inside such a block and only for an address in the
  index of that connection. Everything else goes to the handler that was there before.
- **Reading goes on.** A reader that cannot raise its read mark uses an older one.
- **New pages of the index are written in full**, so that all of a page is in the file before
  it is used. If that fails, the answer is `SQLITE_IOERR_SHMSIZE` (4874).
- **What a caught fault leaves behind is safe to go on with.** SQLite can go on after a
  process that stopped anywhere: whoever comes next sees a header that is not whole, or
  leftovers, and repairs the index. A process that goes on itself needs a bit more:
  - `walCleanupHash` clears leftovers from the end, so that the first one, which tells the
    next writer that there are some, goes last (this one on every system);
  - when a savepoint cannot be undone to its end, `sqlite3BtreeSavepoint` puts the pager in
    its error state, and the connection forgets every page it holds (on every system);
  - `walIndexRecover` takes `isInit` out of the header before it stores anything, so that a
    transaction that has been reading since before does not go on to write while the index is
    only half rebuilt (on every system);
  - at two places the guard is off, and a fault there ends the process: for the last copy of
    the header in `walIndexWriteHdr`, and in `walRestartHdr` between the new header and the
    counters that belong to it. The first to open the database after that builds the index
    anew. Another process that has it open all the while does not: it goes on as after any
    process that stopped there;
  - a checkpoint that ended with a fault makes its connection forget its copy of the header.
- **A rebuild of the index stores four bytes at a time, and only what differs**: SQLite's own
  switch, `SQLITE_SAFER_WALINDEX_RECOVERY`. So each store touches one page and never
  two at once, also with a C library whose `memcpy` stores across the border of two pages.
- **`bunko_wal_faults()`** says how many faults were caught. `bunko-db` calls it. Cargo only
  warns when a `[patch]` is no longer used, so a SQLite without this patch must not link.

All but what is marked "on every system" is compiled on Linux only, not for Android; macOS has
no guard, and Windows its own way. `-DBUNKO_OMIT_WAL_GUARD` (in the environment variable
`LIBSQLITE3_FLAGS`) leaves the guard and that switch out, to compare.

SQLite's test callback (`SQLITE_TESTCTRL_FAULT_INSTALL`) is called with 651 and 652 at the two
places without a guard, and with 653 just before 652. The tests are
`crates/bunko-db/tests/wal_guard.rs`. With `-DSQLITE_DEBUG`, one assertion of SQLite's no
longer holds after a caught fault: `walFramePgno(pWal, iFrame)!=1` in `sqlite3WalUndo`, since
page 1 can then be in the WAL before the commit is done.

### Moving to another version

rusqlite and libsqlite3-sys move together, by hand (Dependabot leaves both alone):

1. Choose the rusqlite version in the top `Cargo.toml`, and see in its `Cargo.toml` on crates.io
   which libsqlite3-sys it takes.
2. Replace `libsqlite3-sys/` with that crate, without `sqlcipher/` and `Cargo.lock`. Put its
   version and its SHA-256 (from crates.io) into `check-sqlite.sh`.
3. In `libsqlite3-sys/`, `patch -p1 --fuzz=0 < ../sqlite-wal-guard.patch`. If a part does not
   fit, SQLite changed there: read the whole function anew. Read in any case what is new
   between `SEH_TRY` and `SEH_EXCEPT` and in the functions called there: a fault at any store
   into the index must leave something the same process can go on with. Then make the patch
   again with `diff -u` between the published `sqlite3/sqlite3.c` and ours (paths `a/`, `b/`).
4. `cargo update -p rusqlite -p libsqlite3-sys`. Cargo must not warn "patch was not used".
5. Run `third_party/check-sqlite.sh` and the whole test suite.
