#!/usr/bin/env bash
# Build Debian packages for amd64 and arm64 in a Lima VM running Debian (macOS).
# The VM runs build-static.sh (static musl binary via cargo-zigbuild) and build-local.sh;
# dpkg-deb checks the result. Packages and .sha256 files land in dist/.
#
# Usage: packaging/debian/build-lima.sh [-f] [amd64] [arm64]   (no architecture: both)
#   -f                     rebuild existing packages of the same version (skipped otherwise)
#   SKYTENDER_LIMA_INSTANCE  Lima instance (default: debian)
#   SKYTENDER_OUT            output directory (default: dist)
#   SKYTENDER_DEB_REVISION   Debian revision (default: 1)
#   SKYTENDER_ZIG_VERSION    zig version in the VM (default: 0.17.1)
# The instance must mount the home directory (Lima default; read-only is enough).
# The script installs missing tools in the VM: build-essential, rustup, rsync, file, curl
# and xz-utils via apt; zig from ziglang.org (SHA-256 verified) into ~/.local; cargo-zigbuild
# via cargo install; Rust stable with the musl targets for x86_64 and aarch64.
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$root"
inst=${SKYTENDER_LIMA_INSTANCE:-debian}
out=${SKYTENDER_OUT:-dist}
zigver=${SKYTENDER_ZIG_VERSION:-0.17.1}
force=false
arches=()
for a in "$@"; do
    case "$a" in
        -f) force=true ;;
        amd64|x86_64) arches+=(amd64) ;;
        arm64|aarch64) arches+=(arm64) ;;
        -h|--help) sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "Unknown argument: $a"; exit 1 ;;
    esac
done
[ ${#arches[@]} -gt 0 ] || arches=(amd64 arm64)

command -v limactl >/dev/null || { echo "limactl not found (brew install lima)"; exit 1; }
case "$root/" in "$HOME"/*) ;; *) echo "The source tree must be under $HOME (Lima mount)"; exit 1 ;; esac

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
revision=${SKYTENDER_DEB_REVISION:-1}
todo=()
for a in "${arches[@]}"; do
    pkg="skytender_${version}-${revision}_$a.deb"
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
vm() { limactl shell --workdir / "$inst" bash -c "export PATH=\$HOME/.cargo/bin:\$HOME/.local/bin:\$PATH; $1"; }
vm 'command -v dpkg-deb >/dev/null' || { echo "'$inst' is not a Debian VM (dpkg-deb not found)"; exit 1; }
vmhome=$(vm 'echo $HOME')

echo "==> Checking tools in $inst"
vm "
set -e
need=()
for p in build-essential rustup rsync file curl xz-utils; do
    dpkg-query -W -f='\${Status}' \"\$p\" 2>/dev/null | grep -q 'ok installed' || need+=(\"\$p\")
done
if [ \${#need[@]} -gt 0 ]; then
    echo \"Installing: \${need[*]}\"
    sudo apt-get update -qq
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \"\${need[@]}\"
fi
rustup toolchain list | grep -q '^stable' || rustup default stable
for t in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
    rustup target list --installed | grep -qx \"\$t\" || rustup target add \"\$t\"
done
if [ \"\$(zig version 2>/dev/null)\" != '$zigver' ]; then
    echo 'Installing zig $zigver'
    meta=\$(curl -fsSL https://ziglang.org/download/index.json | ZV=$zigver ZA=\$(uname -m)-linux python3 -c '
import json, os, sys
d = json.load(sys.stdin)[os.environ[\"ZV\"]][os.environ[\"ZA\"]]
print(d[\"tarball\"], d[\"shasum\"])') || { echo 'zig $zigver not found in the ziglang.org index'; exit 1; }
    read -r url sum <<<\"\$meta\"
    tmp=\$(mktemp -d)
    curl -fsSL -o \"\$tmp/zig.tar.xz\" \"\$url\"
    echo \"\$sum  \$tmp/zig.tar.xz\" | sha256sum -c --quiet
    mkdir -p ~/.local/opt ~/.local/bin
    rm -rf ~/.local/opt/zig-$zigver
    mkdir ~/.local/opt/zig-$zigver
    tar -xJf \"\$tmp/zig.tar.xz\" -C ~/.local/opt/zig-$zigver --strip-components=1
    ln -sfn ~/.local/opt/zig-$zigver/zig ~/.local/bin/zig
    rm -rf \"\$tmp\"
fi
command -v cargo-zigbuild >/dev/null || cargo install --locked cargo-zigbuild
"

echo "==> Syncing source tree to $inst:~/skytender-build"
# target is kept in the VM (incremental builds), dist is recreated.
vm "rsync -a --delete --exclude target --exclude dist --exclude spike \
    --exclude tests/manual/sleepwake-run --exclude .idea \
    '$root/' ~/skytender-build/ && rm -rf ~/skytender-build/dist"

mkdir -p "$out"
for a in "${arches[@]}"; do
    pkg="skytender_${version}-${revision}_$a.deb"
    echo "==> $a"
    vm "cd ~/skytender-build && SKYTENDER_DEB_REVISION=$revision SKYTENDER_LINUX_BUILD=zigbuild packaging/debian/build-local.sh $a \
        && dpkg-deb --info dist/$pkg | grep -E '^ (Package|Version|Architecture):'"
    limactl copy "$inst:$vmhome/skytender-build/dist/$pkg" "$out/$pkg"
    limactl copy "$inst:$vmhome/skytender-build/dist/$pkg.sha256" "$out/$pkg.sha256"
    (cd "$out" && shasum -a 256 -c "$pkg.sha256")
done
ls -l "$out"/skytender_"$version-$revision"_*.deb*
