#!/usr/bin/env bash
# Build Arch packages for x86_64 and aarch64 in a Lima VM running Arch Linux ARM (macOS).
# aarch64 is built natively with makepkg (with tests), x86_64 cross-built with cargo-zigbuild
# (no tests: the binary can't run in the VM). Both land in dist/ with a .sha256.
#
# Usage: packaging/arch/build-lima.sh [-f] [x86_64] [aarch64]   (no architecture: both)
#   -f                     rebuild existing packages of the same version (skipped otherwise)
#   SKYTENDER_LIMA_INSTANCE  Lima instance (default: archlinux)
#   SKYTENDER_OUT            output directory (default: dist)
# The instance must mount the home directory (Lima default; read-only is enough).
# The script installs missing tools (base-devel, rustup, zig, cargo-zigbuild, rsync) and
# the runtime dependencies restic and rclone (checked by makepkg).
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$root"
inst=${SKYTENDER_LIMA_INSTANCE:-archlinux}
out=${SKYTENDER_OUT:-dist}
force=false
arches=()
for a in "$@"; do
    case "$a" in
        -f) force=true ;;
        x86_64|amd64) arches+=(x86_64) ;;
        aarch64|arm64) arches+=(aarch64) ;;
        -h|--help) sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "Unknown argument: $a"; exit 1 ;;
    esac
done
[ ${#arches[@]} -gt 0 ] || arches=(aarch64 x86_64)

command -v limactl >/dev/null || { echo "limactl not found (brew install lima)"; exit 1; }
case "$root/" in "$HOME"/*) ;; *) echo "The source tree must be under $HOME (Lima mount)"; exit 1 ;; esac

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
pkgrel=$(sed -n 's/^pkgrel=//p' packaging/arch/PKGBUILD)
todo=()
for a in "${arches[@]}"; do
    pkg="skytender-$version-$pkgrel-$a.pkg.tar.zst"
    if [ -e "$out/$pkg" ] && ! $force; then
        echo "Skipping $a: $out/$pkg already exists (use -f to rebuild or bump the version)"
    else
        todo+=("$a")
    fi
done
[ ${#todo[@]} -gt 0 ] || { echo "Nothing to build."; exit 0; }
arches=("${todo[@]}")

status=$(limactl list --format '{{.Status}}' "$inst" 2>/dev/null || true)
case "$status" in
    Running) ;;
    "") echo "Lima instance '$inst' doesn't exist (limactl list)"; exit 1 ;;
    *) echo "==> Starting Lima instance $inst"; limactl start "$inst" ;;
esac
vm() { limactl shell --workdir / "$inst" bash -c "$1"; }
vmarch=$(vm 'uname -m')
[ "$vmarch" = aarch64 ] || { echo "Expected an aarch64 VM, '$inst' is $vmarch"; exit 1; }
vmhome=$(vm 'echo $HOME')

echo "==> Checking tools in $inst"
vm '
set -e
need=()
for p in base-devel rustup zig cargo-zigbuild rsync restic rclone; do pacman -Qq "$p" >/dev/null 2>&1 || need+=("$p"); done
if [ ${#need[@]} -gt 0 ]; then
    echo "Installing: ${need[*]}"
    sudo pacman -S --needed --noconfirm "${need[@]}"
fi
rustup toolchain list | grep -q "^stable" || rustup default stable
rustup target list --installed | grep -qx x86_64-unknown-linux-gnu || rustup target add x86_64-unknown-linux-gnu
'

echo "==> Syncing source tree to $inst:~/skytender-build"
vm "rsync -a --delete --exclude target --exclude dist --exclude spike \
    --exclude tests/manual/sleepwake-run --exclude .idea \
    '$root/' ~/skytender-build/ && rm -rf ~/skytender-build/dist"

# makepkg.conf for the x86_64 cross build: switch CARCH, drop the aarch64 compiler flags,
# no strip (the VM's binutils don't know x86-64; cargo strips itself), no tests.
vm 'cat /etc/makepkg.conf - > ~/skytender-makepkg-x86_64.conf <<"CONF"
CARCH="x86_64"
CHOST="x86_64-unknown-linux-gnu"
CFLAGS="-O2 -pipe"
CXXFLAGS="$CFLAGS"
LDFLAGS=""
LTOFLAGS=""
BUILDENV=(!distcc color !ccache !check !sign)
OPTIONS=(!strip docs !libtool !staticlibs emptydirs zipman purge !debug !lto)
CONF'

mkdir -p "$out"
for a in "${arches[@]}"; do
    pkg="skytender-$version-$pkgrel-$a.pkg.tar.zst"
    if [ "$a" = aarch64 ]; then
        echo "==> $a: makepkg native (with tests)"
        vm 'cd ~/skytender-build && packaging/arch/build.sh'
    else
        echo "==> $a: makepkg cross with cargo-zigbuild"
        vm 'cd ~/skytender-build && MAKEPKG_CONF=~/skytender-makepkg-x86_64.conf packaging/arch/build.sh'
    fi
    limactl copy "$inst:$vmhome/skytender-build/dist/$pkg" "$out/$pkg"
    (cd "$out" && shasum -a 256 "$pkg" > "$pkg.sha256" && cat "$pkg.sha256")
done
ls -l "$out"/skytender-"$version"-"$pkgrel"-*.pkg.tar.zst*
