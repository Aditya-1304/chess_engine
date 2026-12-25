#!/bin/bash
# Builds the fastest engine: compile, run the benchmark to see which code is hot,
# then compile again using that profile. Result: target/release/chess_engine
# One-time setup: rustup component add llvm-tools   (without it, a normal build is made)
set -eo pipefail
cd "$(dirname "$0")"
host=$(rustc -vV | sed -n 's/^host: //p')
profdata=$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata
if [ ! -x "$profdata" ]; then
    echo "llvm-tools not installed: making a normal build (2-3% slower)."
    echo "For the fastest engine run: rustup component add llvm-tools"
    exec cargo build --release
fi

work=$PWD/target/pgo
trap 'rm -rf "$work"' EXIT
rm -rf "$work"
mkdir -p "$work/data" target/release
# RUSTFLAGS replaces the flags in .cargo/config.toml, so they are repeated here.
flags=${RUSTFLAGS:-}
[ -f .cargo/config.toml ] && flags="$flags -C target-cpu=x86-64-v3"
build() { RUSTFLAGS="$flags $1" cargo build --release --target "$host" --target-dir "$work/build"; }

echo "[1/3] building with profiling"
build "-Cprofile-generate=$work/data"
echo "[2/3] recording a profile"
"$work/build/$host/release/chess_engine" bench 14
"$profdata" merge -o "$work/merged.profdata" "$work"/data/*.profraw
echo "[3/3] building the optimised engine"
build "-Cprofile-use=$work/merged.profdata"
# Remove first: cargo hard-links this file to its own cached copy.
rm -f target/release/chess_engine
cp "$work/build/$host/release/chess_engine" target/release/chess_engine
echo "Done: target/release/chess_engine"
