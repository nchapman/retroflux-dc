#!/bin/sh
# Run from the checkout root. No content, private paths or inputs in the report.
set -eu
umask 077
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/dc-profile"
case "${1:-}" in
    --prepare) exec cargo run --release --locked --example profile_replay -- "$@" ;;
    --window) out=${4:-}; expected=4 ;;
    *) out=${3:-}; expected=3 ;;
esac
if [ "$#" -ne "$expected" ]; then
    echo 'usage: mise run profile -- CHD RFR NEW_DIRECTORY
       mise run profile -- --prepare CHD RFR_OR_--neutral FIRST COUNT WINDOWS NEW_FILE
       mise run profile -- --window CHD FILE NEW_DIRECTORY' >&2
    exit 2
fi
mkdir -- "$out"
if [ "$expected" = 4 ]; then
    set -- "$1" "$2" "$3"
else
    set -- "$1" "$2"
fi
DC_REVISION=$(git rev-parse HEAD)
if [ -n "$(git status --porcelain)" ]; then
    DC_REVISION="$DC_REVISION-dirty"
fi
DC_TOOLCHAIN=$(rustc --version)
# The build that counts work steps single instructions, so only the interpreter
# does the same in both.
DC_CPU=interpreter
export DC_REVISION DC_TOOLCHAIN DC_CPU
# Build both before timing. Do not relink the default export with profile hooks.
cargo build --release --locked --example profile_replay
cargo build --release --locked --example profile_replay --features profile
cargo run --release --locked --example profile_replay -- "$@" >"$out/timing.json"
cargo run --release --locked --example profile_replay --features profile -- \
    "$@" "$out/timing.json" >"$out/capture.json"
sh tools/lab.sh profile report --input "$out/capture.json" --output "$out/report.json" --html "$out/index.html"
