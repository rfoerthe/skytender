#!/usr/bin/env bash
# Build all packages on the Mac: macOS (.pkg and the installer app as .dmg), Arch (x86_64 +
# aarch64, Lima VM archlinux) and Debian (amd64 + arm64, directly on the Mac with
# build-local.sh). Each lands in dist/ with a .sha256. cargo clean wipes target/ first so everything is built from scratch.
#
# Usage: ./build-all.sh [-f] [macos] [arch] [debian]   (none given: all)
#   -f   rebuild existing packages of the same version (skipped otherwise)
# A failure only aborts that part; the others keep going.
# The individual scripts' environment variables still apply, e.g. SKYTENDER_NOTARY_PROFILE=
# (no notarization), SKYTENDER_DEB_REVISION, SKYTENDER_LIMA_INSTANCE.
set -uo pipefail
cd "$(dirname "$0")"
force=()
parts=()
for a in "$@"; do
    case "$a" in
        -f) force=(-f) ;;
        macos|arch|debian) parts+=("$a") ;;
        -h|--help) sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "Unknown argument: $a"; exit 1 ;;
    esac
done
[ ${#parts[@]} -gt 0 ] || parts=(macos arch debian)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

echo "######## cargo clean ########"
cargo clean || { echo "cargo clean failed"; exit 1; }

ok=(); failed=(); skipped=()
run() {
    local name=$1; shift
    echo
    echo "######## $name ########"
    local start=$SECONDS
    if "$@"; then ok+=("$name ($((SECONDS - start)) s)")
    else failed+=("$name (Exit $?)")
    fi
}

for p in "${parts[@]}"; do
    case "$p" in
        macos)
            if [ -e "dist/skytender-$version.pkg" ] && [ -e "dist/skytender-installer-$version.dmg" ] && [ ${#force[@]} -eq 0 ]; then
                echo "Skipping macOS: dist/skytender-$version.pkg and the installer app already exist (use -f to rebuild)"
                skipped+=(macOS)
            else
                run macOS packaging/macos/build-pkg.sh
            fi ;;
        arch) run Arch packaging/arch/build-lima.sh ${force[@]+"${force[@]}"} ;;
        debian)
            rev=${SKYTENDER_DEB_REVISION:-1}
            debs=()
            for a in amd64 arm64; do
                if [ -e "dist/skytender_$version-${rev}_$a.deb" ] && [ ${#force[@]} -eq 0 ]; then
                    echo "Skipping Debian $a: dist/skytender_$version-${rev}_$a.deb already exists (use -f to rebuild)"
                    skipped+=("Debian $a")
                else
                    debs+=("$a")
                fi
            done
            for a in ${debs[@]+"${debs[@]}"}; do
                run "Debian $a" packaging/debian/build-local.sh "$a"
            done ;;
    esac
done

echo
echo "######## Summary ########"
[ ${#ok[@]} -eq 0 ] || printf 'OK:           %s\n' "${ok[@]}"
[ ${#skipped[@]} -eq 0 ] || printf 'skipped:      %s\n' "${skipped[@]}"
[ ${#failed[@]} -eq 0 ] || printf 'FAILED:       %s\n' "${failed[@]}"
if ls dist/*.sha256 >/dev/null 2>&1; then
    echo
    (cd dist && shasum -a 256 -c ./*.sha256) || failed+=("checksums")
fi
[ ${#failed[@]} -eq 0 ]
