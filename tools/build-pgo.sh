#!/bin/sh
# Native, offline LLVM profile-guided optimization. Never replace target/release.
set -eu
umask 077
if [ "$#" -lt 3 ] || [ $((($# - 1) % 2)) -ne 0 ]; then
    echo 'usage: mise run build:pgo -- NEW_DIRECTORY CHD WINDOW [CHD WINDOW ...]' >&2
    exit 2
fi
host=$(rustc -vV | awk '/^host: / {print $2}')
profdata="$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata"
if [ ! -x "$profdata" ]; then
    echo 'Install llvm-tools-preview for the project Rust toolchain.' >&2
    exit 1
fi
if [ -n "${CARGO_ENCODED_RUSTFLAGS:-}${RUSTFLAGS:-}${LLVM_PROFILE_FILE:-}" ]; then
    echo 'Unset CARGO_ENCODED_RUSTFLAGS, RUSTFLAGS and LLVM_PROFILE_FILE before training.' >&2
    exit 1
fi
mkdir -- "$1"
out=$(cd -- "$1" && pwd -P)
shift
mkdir "$out/raw"
export CARGO_TARGET_DIR="$out/build"
# Let LLVM optimize across the core's module boundaries in both passes.
# Keep the normal release profile and its incremental build costs unchanged.
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
DC_TOOLCHAIN=$(rustc --version)
DC_REVISION=$(git rev-parse HEAD)
if [ -n "$(git status --porcelain)" ]; then
    DC_REVISION="$DC_REVISION-dirty"
fi
export DC_TOOLCHAIN DC_REVISION
bin="$CARGO_TARGET_DIR/$host/release"
# Explicit target keeps instrumentation out of host build scripts and macros.
export CARGO_ENCODED_RUSTFLAGS="-Cprofile-generate=$out/raw"
cargo build --release --locked --target "$host" --target-dir "$out/training" --example profile_replay
train() {
    while [ "$#" -gt 0 ]; do
        # These steps include LLVM counters. Never publish them as Lab timings.
        "$out/training/$host/release/examples/profile_replay" --window "$1" "$2" >/dev/null
        shift 2
    done
}
train "$@"
"$profdata" merge -o "$out/merged.profdata" "$out/raw"
export CARGO_ENCODED_RUSTFLAGS="-Cprofile-use=$out/merged.profdata"
# Resolve features together. Separate builds can change the core's crate
# disambiguator, leaving LLVM unable to match the trained function names.
cargo build --release --locked --target "$host" --workspace --lib --example profile_replay
printf 'Optimized release: %s\n' "$bin"
