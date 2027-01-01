#!/bin/sh
set -eu

# The frozen Mac locks belong to a different Flycast build than Linux's.
if [ "$(uname -s)" = Darwin ]; then
    project=retroflux.macos.toml
    for arg do
        case "$arg" in
            --project|--project=*) project=; break ;;
            --) break ;;
        esac
    done
    if [ -n "$project" ]; then
        set -- --project "$project" "$@"
    fi
fi

# Only an explicit override may bypass the project's pinned toolchain.
if [ -n "${RETROFLUX_LAB:-}" ]; then
    exec "$RETROFLUX_LAB" "$@"
fi

rev=d8d51d9d1b6ef8e4c197e51a0093dd13b701de80
cache="${XDG_CACHE_HOME:-${HOME:+$HOME/.cache}}"
case "$cache" in
    /*) ;;
    *) echo "Lab needs an absolute, private XDG_CACHE_HOME or HOME" >&2; exit 2 ;;
esac
root="$cache/retroflux/lab/$rev"
lab="$root/bin/retroflux-lab"
if [ ! -x "$lab" ]; then
    (umask 077; cargo install --locked --root "$root" --git https://github.com/nchapman/retroflux-sdk.git \
        --rev "$rev" retroflux-lab)
fi
exec "$lab" "$@"
