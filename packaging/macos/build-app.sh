#!/usr/bin/env bash
# Skytender Installer: the native app (SwiftUI, packaging/macos/installer/) that installs, updates
# and removes agent and server, as a disk image. It carries the .pkg from build-pkg.sh and
# uninstall.sh; build-pkg.sh calls this script at the end.
#
#   packaging/macos/build-app.sh [--no-dmg]
#
# Needs dist/skytender-<version>.pkg and Xcode. SKYTENDER_SIGN_APP and SKYTENDER_NOTARY_PROFILE
# work as in build-pkg.sh. --no-dmg stops after the app in target/macos-installer/ (for working on it):
#   SKYTENDER_SETUP_SIMULATE=1 "target/macos-installer/Skytender Installer.app/Contents/MacOS/SkytenderInstaller"
#
# Output: dist/skytender-installer-<version>.dmg
set -euo pipefail
SKYTENDER_NOTARY_PROFILE=${SKYTENDER_NOTARY_PROFILE-general-notary}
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
build=(swift build -c release --arch arm64 --arch x86_64 --package-path "$work/src" --scratch-path "$work/build")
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
    if [ -n "$SKYTENDER_NOTARY_PROFILE" ]; then
        # Covers the app inside as well; the ticket is stapled to the image
        xcrun notarytool submit "$out" --keychain-profile "$SKYTENDER_NOTARY_PROFILE" \
            --wait --output-format json > "$work/notary.json"
        status=$(sed -n 's/.*"status" *: *"\([^"]*\)".*/\1/p' "$work/notary.json")
        subid=$(sed -n 's/.*"id" *: *"\([^"]*\)".*/\1/p' "$work/notary.json")
        echo "Notarization ($(basename "$out")): ${status:-unknown} (ID $subid)"
        if [ "$status" != "Accepted" ]; then
            [ -n "$subid" ] && xcrun notarytool log "$subid" --keychain-profile "$SKYTENDER_NOTARY_PROFILE" >&2
            echo "ERROR: Apple did not notarize $(basename "$out")." >&2
            exit 1
        fi
        xcrun stapler staple "$out"
        spctl -a -vv -t open --context context:primary-signature "$out"
    fi
fi
(cd dist && shasum -a 256 "$(basename "$out")" > "$(basename "$out").sha256" && cat "$(basename "$out").sha256")
echo "$out"
