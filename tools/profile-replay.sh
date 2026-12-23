#!/bin/sh
# Run from the checkout root. No content, private paths or inputs in the report.
set -eu
if [ "$#" -ne 3 ]; then
    echo 'usage: mise run profile -- CHD RFR NEW_DIRECTORY' >&2
    exit 2
fi
umask 077
out=$3
mkdir -- "$out"
DC_REVISION=$(git rev-parse HEAD)
if [ -n "$(git status --porcelain)" ]; then
    DC_REVISION="$DC_REVISION-dirty"
fi
DC_TOOLCHAIN=$(rustc --version)
export DC_REVISION DC_TOOLCHAIN
# Build both before timing. Do not relink the default export with profile hooks.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/dc-profile"
cargo build --release --locked --example profile_replay
cargo build --release --locked --example profile_replay --features profile
cargo run --release --locked --example profile_replay -- "$1" "$2" >"$out/timing.json"
cargo run --release --locked --example profile_replay --features profile -- \
    "$1" "$2" "$out/timing.json" >"$out/capture.json"
sh tools/lab.sh profile report --input "$out/capture.json" --output "$out/report.json" --html "$out/index.html"
