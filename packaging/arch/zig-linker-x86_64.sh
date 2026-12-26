#!/usr/bin/env bash
# rustc adds -Wl,-O1 for optimized GNU targets. Zig 0.16 ignores it with a warning.
# Forward all other arguments to the compiler wrapper selected by cargo-zigbuild.
set -eu
args=()
for arg in "$@"; do
    if [[ "$arg" != -Wl,-O1 ]]; then
        args+=("$arg")
    fi
done
exec "$CC_x86_64_unknown_linux_gnu" "${args[@]}"
