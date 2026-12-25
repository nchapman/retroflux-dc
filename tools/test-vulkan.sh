#!/bin/sh
# Repeat the drawing tests under the Khronos validation layer.
set -eu
log=$(mktemp)
trap 'rm -f "$log"' EXIT
export VK_LOADER_LAYERS_ENABLE='*validation*' VK_LAYER_VALIDATE_SYNC=1
export VK_LOADER_DEBUG=layer

run() {
    status=0
    cargo test --locked -p retroflux-dc "$@" -- --nocapture >"$log" 2>&1 || status=$?
    grep '^test result' "$log" || true
    if [ "$status" -ne 0 ] || grep -q 'Validation Error' "$log"; then
        grep -v '^\[Vulkan Loader\]' "$log" >&2
        echo "the tests or the validation layer found an error" >&2
        exit 1
    fi
    # A layer that is missing or cannot be loaded finds nothing.
    if ! grep -q 'Insert instance layer "VK_LAYER_KHRONOS_validation"' "$log"; then
        echo "the Vulkan validation layer did not load" >&2
        exit 1
    fi
}

run --lib pvr::
run --test hardware
