#!/usr/bin/env bash
# Read-only Mac pilot diagnostic. Does not freeze or change the recording.
set -euo pipefail
: "${RETROFLUX_LAB:?use the trusted macOS Lab from the gameplay handoff}"
if [[ $# -lt 3 || $# -gt 4 ]]; then
    echo 'usage: tools/pilot-diff.sh CORE TRIAL CHD [FRAMES]' >&2
    exit 2
fi
core=$1 trial=$2 disc=$3 frames=${4:-5}
expected=$(python3 -c 'import tomllib; print(tomllib.load(open("retroflux.macos.toml", "rb"))["reference"]["sha256"])')
actual=$(shasum -a 256 "$core")
[[ ${actual%% *} == "$expected" ]] || { echo 'wrong Mac reference digest' >&2; exit 1; }
options=$(python3 -c 'import json,sys; print(*json.load(open(sys.argv[1]))["reference_options"], sep="\n")' "$trial/plan.json")
args=()
while IFS= read -r option; do
    args+=(--reference-option "$option")
done <<< "$options"
ulimit -Sn 4096
exec "$RETROFLUX_LAB" diff --reference "$core" --candidate target/release/libretroflux_dc_libretro.dylib \
    "${args[@]}" --frames "$frames" --first-per-channel \
    --replay-input "$trial/recordings/crazy-taxi-2.rfr" "$disc"
