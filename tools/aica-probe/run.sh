#!/usr/bin/env bash
set -euo pipefail
if (( $# > 1 )); then
    echo "usage: $0 [flycast-repo]" >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
pin=6c97987589022eb883dcdc02c02ed69f1c44d247
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
git -C "${1:-$here/../../.retroflux/upstream}" archive "$pin" core shell/libretro/option_lr.h | tar -x -C "$tmp"
cd "$tmp/core"
case $(uname) in
    Darwin) strip=-Wl,-dead_strip ;;
    Linux) strip=-Wl,--gc-sections ;;
    *) echo "Unsupported host" >&2; exit 1 ;;
esac
"${CXX:-clang++}" -std=c++17 -O1 -fno-strict-aliasing -fwrapv -ffp-contract=off \
    -ffunction-sections -fdata-sections "$strip" -DTARGET_NO_REC -DLIBRETRO \
    -I. -Ideps -Ideps/nowide/include -Ideps/libretro-common/include -I../shell/libretro \
    "$here/probe.cpp" hw/aica/{aica_mem,sgc_if,dsp,dsp_interp}.cpp -o "$tmp/probe"
while read -r name _; do
    "$tmp/probe" "$name" > "$tmp/$name"
    "$tmp/probe" "$name" > "$tmp/repeat"
    cmp "$tmp/$name" "$tmp/repeat"
done < "$here/digests.txt"
cd "$here/../.."
AICA_REFERENCE="$tmp" cargo test --locked --lib aica::tests::differential::timed_voices \
    -- --exact --nocapture | tee "$tmp/result"
# Cargo also succeeds when the filter no longer selects a test.
grep -q "1 passed; 0 failed" "$tmp/result"
