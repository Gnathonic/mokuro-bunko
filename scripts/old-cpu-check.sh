#!/bin/sh
# The program must start, and load ONNX Runtime, on any x86-64 CPU: run a Linux build
# under QEMU's user-mode emulator with its baseline CPU model (`qemu64`: SSE2/SSE3, no
# SSE4, AVX, AVX2 or BMI), which refuses every newer instruction with SIGILL. That
# catches code needing a newer CPU that runs at start-up (C++ static initialisers run
# before `main`, the way ONNX Runtime's static build did) and in ONNX Runtime's own
# initialisation (`doctor` loads it and lists its providers).
#
#   scripts/old-cpu-check.sh <path to mokuro-bunko>
#
#   QEMU=<qemu-x86_64>      the emulator (default: qemu-x86_64 on PATH)
#   QEMU_IMAGE=<image>      run against this container image's system libraries
#                           (exported with docker; its glibc must be as new as the
#                           one the binary was linked against)
#   QEMU_SYSROOT=<dir>      or against the system libraries under <dir>
#
# User-mode QEMU runs the guest with the host's own loader and libraries unless told
# otherwise (`-L`), and a host's libraries may themselves be built for a newer CPU
# (distributions now ship x86-64-v3 builds): then the check would fail on code that
# is not ours. CI therefore points it at a baseline distribution's libraries.
#
# CI installs QEMU with `apt-get install qemu-user`.
set -eu

bin=$(realpath "$1")
qemu="${QEMU:-qemu-x86_64}"
cpu="${QEMU_CPU:-qemu64}"
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT

sysroot="${QEMU_SYSROOT:-}"
if [ -n "${QEMU_IMAGE:-}" ]; then
	sysroot="$home/sysroot"
	mkdir "$sysroot"
	c=$(docker create "$QEMU_IMAGE" true)
	docker export "$c" | tar -x -C "$sysroot"
	docker rm "$c" >/dev/null
fi

# In the scratch home, so a crash's core file (QEMU writes one) lands there too.
run() {
	cd "$home" && env -i PATH=/usr/bin:/bin HOME="$home" XDG_CONFIG_HOME="$home/config" \
		XDG_DATA_HOME="$home/data" XDG_CACHE_HOME="$home/cache" \
		"$qemu" -cpu "$cpu" ${sysroot:+-L "$sysroot"} "$bin" "$@"
}

where="QEMU -cpu $cpu, libraries from ${QEMU_IMAGE:-${sysroot:-the host}}"
echo "== $bin --version ($where)"
run --version
echo "== $bin doctor ($where)"
# doctor exits 0 with warnings (no models, no backend pack); only a crash or a failed
# check fails it.
out=$(run doctor 2>&1) || {
	echo "$out"
	echo "doctor failed under -cpu $cpu" >&2
	exit 1
}
echo "$out"
# Only the full build carries ONNX Runtime: anything else is the wrong binary. It must
# have loaded it, not skipped it.
for line in 'PASS +Build: full' 'PASS +ONNX Runtime: [0-9]'; do
	echo "$out" | grep -E "$line" >/dev/null || {
		echo "no '$line' line under -cpu $cpu: not the full build, or ONNX Runtime did not load" >&2
		exit 1
	}
done
echo "OK: starts and loads its runtime on a baseline x86-64 CPU"
