#!/bin/sh
# The program must start, and load ONNX Runtime, on any x86-64 CPU: run a Linux build
# under QEMU's user-mode emulator with its baseline CPU model (`qemu64`: SSE2/SSE3, no
# SSE4, AVX, AVX2 or BMI), which refuses every newer instruction with SIGILL. That
# catches code needing a newer CPU that runs at start-up (C++ static initialisers run
# before `main`, the way ONNX Runtime's static build did) and in ONNX Runtime's own
# initialisation (`doctor` loads it and lists its providers).
#
#   scripts/old-cpu-check.sh <path to mokuro-bunko>   (QEMU=<qemu-x86_64> to pick one)
#
# CI installs QEMU with `apt-get install qemu-user`.
set -eu

bin=$(realpath "$1")
qemu="${QEMU:-qemu-x86_64}"
cpu="${QEMU_CPU:-qemu64}"
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT

# In the scratch home, so a crash's core file (QEMU writes one) lands there too.
run() {
	cd "$home" && env -i PATH=/usr/bin:/bin HOME="$home" XDG_CONFIG_HOME="$home/config" \
		XDG_DATA_HOME="$home/data" XDG_CACHE_HOME="$home/cache" \
		"$qemu" -cpu "$cpu" "$bin" "$@"
}

echo "== $bin --version (QEMU -cpu $cpu)"
run --version
echo "== $bin doctor (QEMU -cpu $cpu)"
# doctor exits 0 with warnings (no models, no backend pack); only a crash or a failed
# check fails it.
out=$(run doctor 2>&1) || {
	echo "$out"
	echo "doctor failed under -cpu $cpu" >&2
	exit 1
}
echo "$out"
# A full build must have loaded ONNX Runtime, not skipped it.
if echo "$out" | grep -q 'Build: full'; then
	echo "$out" | grep -E 'PASS +ONNX Runtime: [0-9]' >/dev/null || {
		echo "ONNX Runtime did not load under -cpu $cpu" >&2
		exit 1
	}
fi
echo "OK: starts and loads its runtime on a baseline x86-64 CPU"
