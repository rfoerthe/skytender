#!/usr/bin/env bash
# Skytender Installer: the native app (SwiftUI, packaging/macos/installer/) that installs, updates
# and removes agent and server, as a disk image. It carries the .pkg from build-pkg.sh and
# uninstall.sh; build-pkg.sh calls this script at the end.
#
#   packaging/macos/build-app.sh [--no-dmg]
#
# Needs dist/skytender-<version>.pkg and Xcode. Signing and notarization
# work as in build-pkg.sh. --no-dmg stops after the app in target/macos-installer/ (for working on it):
#   SKYTENDER_SETUP_SIMULATE=1 "target/macos-installer/Skytender Installer.app/Contents/MacOS/SkytenderInstaller"
#
# Output: dist/skytender-installer-<version>.dmg
set -euo pipefail
cd "$(dirname "$0")/../.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
pkg="dist/skytender-$version.pkg"
src=packaging/macos/installer
work=target/macos-installer
app="$work/Skytender Installer.app"
dmg=1
[ "${1:-}" = --no-dmg ] && dmg=
[ -f "$pkg" ] || { echo "ERROR: $pkg is missing; run packaging/macos/build-pkg.sh first." >&2; exit 1; }

if [ -z "${SKYTENDER_SIGN_APP:-}" ]; then
    ids=$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/.*"\(Developer ID Application: .*\)"$/\1/p' | sort -u)
    [ "$(printf '%s' "$ids" | grep -c .)" = 1 ] && SKYTENDER_SIGN_APP=$ids
fi

if [ -n "$dmg" ] && [ -n "${SKYTENDER_SIGN_APP:-}" ]; then
    source packaging/macos/notary.sh
    notary_init
fi

# A standalone app build can pick up an older package of the same version.
(
    expanded=$(mktemp -d)
    trap 'rm -rf "$expanded"' EXIT
    pkgutil --expand-full "$pkg" "$expanded/pkg"
    if [ "$(lipo -archs "$expanded/pkg/skytender-core.pkg/Payload/usr/local/bin/skytender")" != arm64 ]; then
        echo "ERROR: $pkg must contain only arm64. Rebuild it with packaging/macos/build-pkg.sh." >&2
        exit 1
    fi
)

# Build from a copy of the sources: the helper gets the checksums of the two files it runs as root
sha() { shasum -a 256 "$1" | cut -d' ' -f1; }
mkdir -p "$work/src"
rsync -a --delete --exclude Payload.swift "$src/" "$work/src/"
cat > "$work/Payload.swift" <<SWIFT
let packageSHA256 = "$(sha "$pkg")"
let uninstallSHA256 = "$(sha packaging/macos/uninstall.sh)"
SWIFT
cmp -s "$work/Payload.swift" "$work/src/Sources/SetupHelper/Payload.swift" \
    || cp "$work/Payload.swift" "$work/src/Sources/SetupHelper/Payload.swift"
build=(swift build -c release --arch arm64 --package-path "$work/src" --scratch-path "$work/build")
"${build[@]}"
bin=$("${build[@]}" --show-bin-path)

rm -rf "$app"
install -d "$app/Contents/MacOS" "$app/Contents/Helpers" "$app/Contents/Resources"
install -m755 "$bin/SkytenderInstaller" "$app/Contents/MacOS/"
install -m755 "$bin/SetupHelper" "$app/Contents/Helpers/"
install -m644 "$src/AppIcon.icns" "$app/Contents/Resources/"
install -m644 "$pkg" "$app/Contents/Resources/skytender.pkg"
install -m755 packaging/macos/uninstall.sh "$app/Contents/Resources/"
sed -e "s/@VERSION@/$version/" "$src/Info.plist" > "$app/Contents/Info.plist"
xattr -cr "$app"
if [ -n "${SKYTENDER_SIGN_APP:-}" ]; then
    echo "Signing the app with: $SKYTENDER_SIGN_APP"
    sign=(codesign --force --options runtime --timestamp --sign "$SKYTENDER_SIGN_APP")
else
    echo "WARNING: the app is signed ad hoc – Gatekeeper blocks it after a download."
    sign=(codesign --force --sign -)
fi
"${sign[@]}" --identifier de.skytender.installer.helper "$app/Contents/Helpers/SetupHelper"
"${sign[@]}" "$app"
codesign --verify --strict --deep --verbose=1 "$app"
[ -n "$dmg" ] || { echo "$app"; exit 0; }

out="dist/skytender-installer-$version.dmg"
rm -rf "$work/dmg"
install -d "$work/dmg"
ditto "$app" "$work/dmg/Skytender Installer.app"
hdiutil create -quiet -volname "Skytender Installer $version" -srcfolder "$work/dmg" -fs HFS+ -format UDZO -ov "$out"
rm -rf "$work/dmg"
if [ -n "${SKYTENDER_SIGN_APP:-}" ]; then
    codesign --force --timestamp --sign "$SKYTENDER_SIGN_APP" "$out"
    if [ "$SKYTENDER_NOTARIZE" = 1 ]; then
        # Covers the app inside as well; the ticket is stapled to the image
        notarize "$out" "$work/notary.json"
        xcrun stapler staple "$out"
        spctl -a -vv -t open --context context:primary-signature "$out"
    fi
fi
(cd dist && shasum -a 256 "$(basename "$out")" > "$(basename "$out").sha256" && cat "$(basename "$out").sha256")
echo "$out"
