# Our own copies of other people's code

## `libsqlite3-sys`

The crate that rusqlite takes SQLite from: version 0.37.0, with SQLite 3.51.3. The workspace's
`[patch.crates-io]` (in the top `Cargo.toml`) puts this copy in the place of the one on
crates.io. The crate is MIT-licensed (`libsqlite3-sys/LICENSE`), SQLite is in the public domain.

**It is the published crate, byte for byte.** Two things are left out: `sqlcipher/` (another
library, never built here) and the crate's own `Cargo.lock`. To check that:

    third_party/check-sqlite.sh

It downloads the crate from crates.io, compares its SHA-256 with the one in the script (the
one `Cargo.lock` had while the crate came from there) and then every file. CI runs it.

Never edit a file in `libsqlite3-sys/` for tidiness, and do not format it.

### Moving to another version

rusqlite and libsqlite3-sys move together, by hand (Dependabot leaves both alone):

1. Choose the rusqlite version in the top `Cargo.toml`, and see in its `Cargo.toml` on crates.io
   which libsqlite3-sys it takes.
2. Replace `libsqlite3-sys/` with that crate, without `sqlcipher/` and `Cargo.lock`. Put its
   version and its SHA-256 (from crates.io) into `check-sqlite.sh`.
3. `cargo update -p rusqlite -p libsqlite3-sys`. Cargo must not warn "patch was not used".
4. Run `third_party/check-sqlite.sh` and the whole test suite.
