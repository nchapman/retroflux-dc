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
compare() {
    local test=$1
    shift
    cd "$tmp/core"
    "${CXX:-clang++}" -std=c++17 -O1 -fno-strict-aliasing -fwrapv -ffp-contract=off \
        -ffunction-sections -fdata-sections "$strip" -DLIBRETRO \
        -I. -Ideps -Ideps/nowide/include -Ideps/libretro-common/include -I../shell/libretro \
        "$here/probe.cpp" hw/aica/{aica,aica_if,aica_mem,sgc_if,dsp,dsp_interp}.cpp \
        hw/arm7/{arm7,arm_mem}.cpp "$@" -o "$tmp/probe"
    "$tmp/probe" < "$here/driver.hex" > "$tmp/reference"
    "$tmp/probe" < "$here/driver.hex" > "$tmp/repeat"
    cmp "$tmp/reference" "$tmp/repeat"
    cd "$here/../.."
    SOUND_REFERENCE="$tmp/reference" cargo test --locked --lib "sound::tests::differential::$test" \
        -- --exact --nocapture | tee "$tmp/result"
    grep -q '1 passed; 0 failed' "$tmp/result"
}

compare timer_driver -DTARGET_NO_REC
if [[ $(uname -sm) == "Darwin arm64" ]]; then
    cd "$tmp/core"
    compare block_driver -DTARGET_MAC -DFEAT_DSPREC=DYNAREC_NONE -Ideps/vixl \
        hw/arm7/{arm7_rec,arm7_rec_arm64}.cpp linux/{posix_vmem,unwind_info}.cpp \
        deps/vixl/*.cc deps/vixl/aarch64/{assembler,assembler-sve,instructions,macro-assembler,macro-assembler-sve,operands,registers,pointer-auth}-aarch64.cc
fi
