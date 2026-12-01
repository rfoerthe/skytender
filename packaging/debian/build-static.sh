#!/usr/bin/env bash
# Static Linux binary (musl) – runs on Debian, Ubuntu, Arch, … without a glibc dependency.
# Usage: packaging/debian/build-static.sh [x86_64|aarch64]  → target/<triple>/release/skytender
# No argument: the host architecture on Linux, otherwise (macOS) x86_64.
#
# Two methods, picked automatically:
#  - musl-gcc (Linux): Arch: pacman -S musl rust-musl · Debian/Ubuntu: apt install musl-tools
#    + rustup target add <arch>-unknown-linux-musl
#  - cargo-zigbuild (macOS, also Linux without musl-gcc): brew install zig cargo-zigbuild
#    + rustup target add <arch>-unknown-linux-musl
# SKYTENDER_LINUX_BUILD=musl-gcc|zigbuild forces a method.
set -euo pipefail
cd "$(dirname "$0")/../.."
if [ -n "${1:-}" ]; then arch=$1
elif [ "$(uname -s)" = Linux ]; then arch=$(uname -m)
else arch=x86_64   # the Mac (arm64) builds for the Linux machines, not for itself
fi
case "$arch" in
    x86_64|amd64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) echo "Unknown architecture: $arch (x86_64 or aarch64)"; exit 1 ;;
esac
triple="$arch-unknown-linux-musl"
echo "==> $triple"

mode=${SKYTENDER_LINUX_BUILD:-}
# musl-gcc only compiles for the host architecture; for another one only a cross musl-gcc will do.
cc=$(command -v "$arch-linux-musl-gcc" || true)
if [ -z "$cc" ] && [ "$(uname -m)" = "$arch" ]; then cc=$(command -v musl-gcc || true); fi
if [ -z "$mode" ]; then
    if [ "$(uname -s)" = Linux ] && [ -n "$cc" ]; then mode=musl-gcc
    elif command -v cargo-zigbuild >/dev/null && command -v zig >/dev/null; then mode=zigbuild
    elif [ "$(uname -s)" = Linux ]; then
        echo "musl-gcc not found (Arch: pacman -S musl, Debian: apt install musl-tools) – or install zig + cargo-zigbuild"; exit 1
    else
        echo "zig/cargo-zigbuild not found (macOS: brew install zig cargo-zigbuild)"; exit 1
    fi
fi
if command -v rustup >/dev/null && ! rustup target list --installed | grep -qx "$triple"; then
    echo "Rust target missing: rustup target add $triple"; exit 1
fi

case "$mode" in
    musl-gcc)
        [ -n "$cc" ] || { echo "musl-gcc not found"; exit 1; }
        # Only compile the C dependencies (ring, SQLite) with musl-gcc; linking uses Rust's
        # own musl target (static, crt-static is the default). musl-gcc as the linker would
        # produce a broken hybrid (static + loader → crash).
        export "CC_${triple//-/_}=$cc"
        cargo build --release --locked --target "$triple" -p skytender
        ;;
    zigbuild)
        # zig compiles the C dependencies and links against its bundled musl.
        cargo zigbuild --release --locked --target "$triple" -p skytender
        ;;
    *) echo "SKYTENDER_LINUX_BUILD must be musl-gcc or zigbuild"; exit 1 ;;
esac

bin="target/$triple/release/skytender"
info=$(file "$bin" 2>/dev/null || true)
echo "$info"
# A static binary has no program interpreter (ld-linux/ld-musl).
if command -v readelf >/dev/null; then
    if readelf -l "$bin" | grep -q INTERP; then
        echo "ERROR: $bin needs a loader (not static)"; exit 1
    fi
elif grep -q "interpreter" <<<"$info"; then
    echo "ERROR: $bin needs a loader (not static)"; exit 1
fi
if [ "$(uname -s)" = Linux ] && [ "$(uname -m)" = "$arch" ]; then
    "$bin" --version
fi
echo "$bin"
