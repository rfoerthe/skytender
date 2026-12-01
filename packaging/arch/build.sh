#!/usr/bin/env bash
# Build the Arch package from the source tree: create the source tarball, run makepkg.
# Usage: packaging/arch/build.sh  → dist/skytender-<ver>-<rel>-<arch>.pkg.tar.zst
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
cp "$root/packaging/arch/PKGBUILD" "$root/packaging/arch/skytender.install" "$work/"
sed -i "s/^pkgver=.*/pkgver=$version/" "$work/PKGBUILD"
tar --exclude=./target --exclude=./dist --exclude=./spike --exclude='./tests/manual/sleepwake-run' \
    --transform "s,^\.,skytender-$version," -C "$root" -czf "$work/skytender-$version.tar.gz" .
# Pin PKGEXT to zstd: Arch Linux ARM sets .pkg.tar.xz in its makepkg.conf.
(cd "$work" && PKGEXT=.pkg.tar.zst makepkg -f --noconfirm)
mkdir -p "$root/dist"
cp "$work"/skytender-*.pkg.tar.zst "$root/dist/"
ls "$root"/dist/skytender-*.pkg.tar.zst
