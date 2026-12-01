#!/usr/bin/env bash
# Build a .deb without dpkg-deb – runs on Linux (GNU tools) and macOS (BSD tools).
# The script writes the ar archive itself; macOS ar produces a format dpkg can't read.
# Usage → dist/skytender_<version>-<revision>_<arch>.deb
#   packaging/debian/build-local.sh                   builds amd64 and arm64: each binary with
#                                                     build-static.sh, then packages it
#   packaging/debian/build-local.sh amd64|arm64       only the given architecture
#   packaging/debian/build-local.sh <binary> [arch]   packages a prebuilt binary; the architecture
#                                                     is read from it, a given one must match
set -euo pipefail
umask 022
root="$(cd "$(dirname "$0")/../.." && pwd)"
case "${1:-}" in
    -h|--help) sed -n '4,9p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    "")
        # No argument: both architectures, each in its own run.
        "$0" amd64
        "$0" arm64
        exit 0
        ;;
    amd64|arm64)
        case "$1" in amd64) a=x86_64 ;; arm64) a=aarch64 ;; esac
        # build-static.sh prints the binary's path on its last line.
        bin=$("$root/packaging/debian/build-static.sh" "$a" | tee /dev/stderr | tail -1)
        bin="$root/$bin"
        set -- "$bin" "$1"
        ;;
    *) bin=$1 ;;
esac
[ -f "$bin" ] || { echo "Binary not found: $bin"; exit 1; }
case "$(file -b "$bin")" in
    ELF*x86-64*) binarch=amd64 ;;
    ELF*aarch64*) binarch=arm64 ;;
    *) echo "$bin is not a Linux binary for x86-64 or aarch64: $(file -b "$bin")"; exit 1 ;;
esac
arch=${2:-$binarch}
case "$arch" in amd64|arm64) ;; *) echo "Architecture must be amd64 or arm64"; exit 1 ;; esac
[ "$arch" = "$binarch" ] || { echo "$bin is $binarch, not $arch"; exit 1; }
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
# Debian revision: counts package rebuilds of the same software version (like pkgrel on Arch).
revision=${SKYTENDER_DEB_REVISION:-1}
case "$revision" in [0-9]*) ;; *) echo "SKYTENDER_DEB_REVISION must start with a digit"; exit 1 ;; esac
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
d="$work/data"; c="$work/control"

# install -D only exists in GNU; BSD install treats -D differently.
inst() { mkdir -p "$(dirname "$3")"; install -m "$1" "$2" "$3"; }

inst 755 "$bin" "$d/usr/bin/skytender"
inst 644 "$root/packaging/systemd/skytender-agent.service" "$d/lib/systemd/system/skytender-agent.service"
inst 644 "$root/packaging/systemd/skytender-server.service" "$d/lib/systemd/system/skytender-server.service"
inst 644 "$root/packaging/systemd/skytender.sysusers" "$d/usr/lib/sysusers.d/skytender.conf"
inst 644 "$root/packaging/systemd/skytender.tmpfiles" "$d/usr/lib/tmpfiles.d/skytender.conf"
inst 644 "$root/packaging/README.md" "$d/usr/share/doc/skytender/README.md"
inst 644 "$root/docs/ROLLOUT.md" "$d/usr/share/doc/skytender/ROLLOUT.md"
size=$(du -sk "$d" | cut -f1)
mkdir -p "$c"
cat > "$c/control" <<CTL
Package: skytender
Version: $version-$revision
Architecture: $arch
Maintainer: Skytender <root@localhost>
Installed-Size: $size
Section: admin
Conflicts: cbackup
Replaces: cbackup
Priority: optional
Recommends: rclone
Suggests: restic
Description: Centrally managed restic backups (agent and server)
 Skytender backs up directories to the cloud with restic via rclone. Agents
 are discovered on the LAN via mDNS and scheduled centrally from a web server.
 Requires restic >= 0.17 (official binary recommended) and rclone.
CTL
install -m755 "$root/packaging/debian/deb/postinst" "$c/postinst"
install -m755 "$root/packaging/debian/deb/prerm" "$c/prerm"
printf '2.0\n' > "$work/debian-binary"

# Owner root, no extended attributes (otherwise bsdtar packs ._* files and xattrs).
tarflags=(--owner=0 --group=0 --numeric-owner)
if tar --version 2>/dev/null | grep -q bsdtar; then
    export COPYFILE_DISABLE=1
    tarflags+=(--format=ustar --no-mac-metadata --no-xattrs --no-acls --no-fflags)
fi
tar "${tarflags[@]}" -C "$c" -czf "$work/control.tar.gz" .
tar "${tarflags[@]}" -C "$d" -czf "$work/data.tar.gz" .

# ar archive in the common System V/GNU format: "!<arch>\n", a 60-byte header per member,
# data padded to an even length.
mtime=${SOURCE_DATE_EPOCH:-$(date +%s)}
ar_member() {
    local name=$1 file=$2 size
    size=$(wc -c < "$file" | tr -d ' ')
    printf '%-16s%-12s%-6s%-6s%-8s%-10s`\n' "$name" "$mtime" 0 0 100644 "$size"
    cat "$file"
    if [ $((size % 2)) -eq 1 ]; then printf '\n'; fi
}
mkdir -p "$root/dist"
out="$root/dist/skytender_${version}-${revision}_${arch}.deb"
{
    printf '!<arch>\n'
    ar_member debian-binary "$work/debian-binary"
    ar_member control.tar.gz "$work/control.tar.gz"
    ar_member data.tar.gz "$work/data.tar.gz"
} > "$out"
# Checksum in sha256sum (Linux) / shasum (macOS) format: "<hash>  <file>"
(
    cd "$root/dist"
    f=$(basename "$out")
    if command -v sha256sum >/dev/null; then sha256sum "$f"; else shasum -a 256 "$f"; fi > "$f.sha256"
    cat "$f.sha256"
)
echo "$out"
