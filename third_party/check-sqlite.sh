#!/bin/sh
# Is third_party/libsqlite3-sys the published crate, the patches beside this script, and
# nothing else? Every byte is compared; exit status 1 when anything differs.
#
#   third_party/check-sqlite.sh                      # downloads the crate from crates.io
#   third_party/check-sqlite.sh <file>.crate         # or takes one that is already here
set -eu

version=0.37.0
# What crates.io lists for this version, and what Cargo.lock held while it came from there.
sha256=b1f111c8c41e7c61a49cd34e44c7619462967221a6443b0ec299e0ac30cfb9b1

here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

crate=${1:-}
if [ -z "$crate" ]; then
	crate=$tmp/download.crate
	curl -sSfL --retry 3 -o "$crate" \
		"https://static.crates.io/crates/libsqlite3-sys/libsqlite3-sys-$version.crate"
fi
echo "$sha256  $crate" | sha256sum -c - >/dev/null
tar -xzf "$crate" -C "$tmp"
published=$tmp/libsqlite3-sys-$version

# Left out of our copy: the source of SQLCipher (10 MB, another library, never built here),
# and the crate's own lock file, which cargo does not read in a dependency.
rm -r "$published/sqlcipher" "$published/Cargo.lock"

what="libsqlite3-sys $version as published"
for patch in "$here"/*.patch; do
	[ -e "$patch" ] || continue
	patch -s -d "$published" -p1 --fuzz=0 --no-backup-if-mismatch <"$patch"
	what="$what + ${patch##*/}"
done
if diff -r "$published" "$here/libsqlite3-sys" >"$tmp/diff"; then
	echo "third_party/libsqlite3-sys is $what"
else
	head -c 4000 "$tmp/diff"
	echo "third_party/libsqlite3-sys differs from $what" >&2
	exit 1
fi
