#!/usr/bin/env bash
set -euo pipefail
check=false
if [[ ${1:-} == --check ]]; then
    check=true
    shift
fi
if (( $# > 1 )); then
    echo "usage: $0 [--check] [flycast-repo]" >&2
    exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
cd "${1:-$here/../../.retroflux/upstream}"
pin=6c97987589022eb883dcdc02c02ed69f1c44d247
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
git archive "$pin" core | tar -x -C "$tmp"
cd "$tmp/core"
case $(uname) in
    Darwin) strip=-Wl,-dead_strip ;;
    Linux) strip=-Wl,--gc-sections ;;
    *) echo "Unsupported host" >&2; exit 1 ;;
esac
"${CXX:-clang++}" -std=c++17 -O1 -fno-strict-aliasing -fwrapv -ffp-contract=off \
    -ffunction-sections -fdata-sections "$strip" -DTARGET_NO_REC \
    -I. -Ideps -Ideps/nowide/include "$here/probe.cpp" \
    hw/sh4/interpr/sh4_{interpreter,opcodes,fpu}.cpp \
    hw/sh4/sh4_{opcode_list,core_regs,rom,cycles,interrupts}.cpp \
    hw/sh4/modules/{mmu,fastmmu}.cpp -o "$tmp/probe"
"$tmp/probe" > "$tmp/first"
"$tmp/probe" > "$tmp/second"
cmp "$tmp/first" "$tmp/second"
if "$check"; then
    cmp "$here/trace.txt" "$tmp/first"
    "$tmp/probe" --blocks | tee "$tmp/blocks"
    cmp "$here/blocks.txt" "$tmp/blocks"
else
    cat "$tmp/first"
fi
