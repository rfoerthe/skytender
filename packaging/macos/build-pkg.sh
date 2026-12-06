#!/usr/bin/env bash
# macOS package: universal binary (arm64 + x86_64), signed and notarized.
#
#   packaging/macos/build-pkg.sh                              # Developer ID + profile general-notary
#   SKYTENDER_NOTARY_PROFILE=<profile> packaging/macos/build-pkg.sh    # different notary profile
#   SKYTENDER_NOTARY_PROFILE= packaging/macos/build-pkg.sh             # sign only, don't notarize
#   SKYTENDER_SIGN_APP="Developer ID Application: Name (TEAMID)" \    # if there are several identities
#   SKYTENDER_SIGN_PKG="Developer ID Installer: Name (TEAMID)" \      # if there are several installer identities
#   packaging/macos/build-pkg.sh
#
# Without a Developer ID identity (another Mac), sign ad hoc:
#   SKYTENDER_NOTARY_PROFILE= packaging/macos/build-pkg.sh
#
# Create the notary profile once (app-specific password from appleid.apple.com):
#   xcrun notarytool store-credentials general-notary --apple-id <id> --team-id <TEAMID>
#
# Output: dist/skytender-<version>.pkg
set -euo pipefail
# Default profile; setting it empty (SKYTENDER_NOTARY_PROFILE=) turns notarization off.
SKYTENDER_NOTARY_PROFILE=${SKYTENDER_NOTARY_PROFILE-general-notary}
root="$(cd "$(dirname "$0")/../.." && pwd)"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
cd "$root"
for t in aarch64-apple-darwin x86_64-apple-darwin; do
    cargo build --release --locked -p skytender --target "$t"
done
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
pkgroot="$work/root"
install -d "$pkgroot/usr/local/bin" "$pkgroot/Library/LaunchDaemons" "$pkgroot/usr/local/share/skytender"
lipo -create -output "$pkgroot/usr/local/bin/skytender" \
    target/aarch64-apple-darwin/release/skytender target/x86_64-apple-darwin/release/skytender
chmod 755 "$pkgroot/usr/local/bin/skytender"
lipo -info "$pkgroot/usr/local/bin/skytender"

# Without SKYTENDER_SIGN_APP: use the only "Developer ID Application" identity available.
# Notarization requires a Developer ID signature – abort if there's a profile but no identity.
if [ -z "${SKYTENDER_SIGN_APP:-}" ]; then
    ids=$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/.*"\(Developer ID Application: .*\)"$/\1/p' | sort -u)
    if [ "$(printf '%s' "$ids" | grep -c .)" = 1 ]; then
        SKYTENDER_SIGN_APP=$ids
        echo "Signing with: $SKYTENDER_SIGN_APP"
    elif [ -n "${SKYTENDER_NOTARY_PROFILE:-}" ]; then
        echo "ERROR: notarization (profile $SKYTENDER_NOTARY_PROFILE) needs a Developer ID signature." >&2
        echo "Set SKYTENDER_SIGN_APP or build ad hoc with SKYTENDER_NOTARY_PROFILE=;" >&2
        echo "identities found:" >&2
        printf '  %s\n' ${ids:+"$ids"} "(no unique one)" >&2
        exit 1
    fi
fi

if [ -n "${SKYTENDER_SIGN_APP:-}" ]; then
    # Hardened runtime + timestamp: required for notarization; a stable signature
    # → macOS keeps Full Disk Access across updates.
    codesign --force --options runtime --timestamp --identifier de.skytender.skytender \
        --sign "$SKYTENDER_SIGN_APP" "$pkgroot/usr/local/bin/skytender"
    codesign --verify --strict --verbose=2 "$pkgroot/usr/local/bin/skytender"
    if [ -n "${SKYTENDER_NOTARY_PROFILE:-}" ]; then
        ditto -c -k --keepParent "$pkgroot/usr/local/bin/skytender" "$work/skytender.zip"
        xcrun notarytool submit "$work/skytender.zip" --keychain-profile "$SKYTENDER_NOTARY_PROFILE" \
            --wait --output-format json > "$work/notary.json"
        status=$(sed -n 's/.*"status" *: *"\([^"]*\)".*/\1/p' "$work/notary.json")
        subid=$(sed -n 's/.*"id" *: *"\([^"]*\)".*/\1/p' "$work/notary.json")
        echo "Notarization: ${status:-unknown} (ID $subid)"
        if [ "$status" != "Accepted" ]; then
            [ -n "$subid" ] && xcrun notarytool log "$subid" --keychain-profile "$SKYTENDER_NOTARY_PROFILE" >&2
            echo "ERROR: Apple did not notarize the binary." >&2
            exit 1
        fi
        # A bare binary can't be stapled; Gatekeeper checks the ticket online.
    fi
else
    echo "WARNING: unsigned (ad hoc) – Full Disk Access must be granted again after every update."
    codesign --force --sign - --identifier de.skytender.skytender "$pkgroot/usr/local/bin/skytender"
fi

install -m644 packaging/macos/de.skytender.agent.plist "$pkgroot/Library/LaunchDaemons/"
install -m644 packaging/macos/de.skytender.server.plist "$pkgroot/usr/local/share/skytender/"
install -m755 packaging/macos/uninstall.sh "$pkgroot/usr/local/share/skytender/"
install -m644 packaging/README.md docs/ROLLOUT.md "$pkgroot/usr/local/share/skytender/"

# No extended attributes (otherwise ._* files end up in the package). The com.apple.provenance
# attribute set by macOS can't be removed; it turns back into an attribute on install,
# no ._ files are created.
xattr -cr "$pkgroot"
export COPYFILE_DISABLE=1
mkdir -p dist
out="dist/skytender-$version.pkg"
# Package signature: without SKYTENDER_SIGN_PKG, use the only "Developer ID Installer" identity.
# Gatekeeper only allows a downloaded .pkg to be installed by double-click if it is signed,
# notarized and stapled.
if [ -z "${SKYTENDER_SIGN_PKG:-}" ]; then
    pids=$(security find-identity -v 2>/dev/null | sed -n 's/.*"\(Developer ID Installer: .*\)"$/\1/p' | sort -u)
    if [ "$(printf '%s' "$pids" | grep -c .)" = 1 ]; then
        SKYTENDER_SIGN_PKG=$pids
    fi
fi
sign=()
if [ -n "${SKYTENDER_SIGN_PKG:-}" ]; then
    echo "Signing package with: $SKYTENDER_SIGN_PKG"
    sign=(--sign "$SKYTENDER_SIGN_PKG" --timestamp)
fi
# The payload as a component package, wrapped by productbuild into the .pkg that is shipped:
# that adds the Installer window's background (the Skytender mark), a welcome page and a
# closing page with the next steps (packaging/macos/resources/). Only the outer package is signed.
pkgbuild --root "$pkgroot" --scripts packaging/macos/scripts --identifier de.skytender.pkg \
    --version "$version" --install-location / "$work/skytender-component.pkg"
res=packaging/macos/resources
install -d "$work/resources"
install -m644 "$res/background.tiff" "$res/welcome.html" "$res/conclusion.html" "$work/resources/"
sed -e "s/@VERSION@/$version/" -e "s/@COMPONENT@/skytender-component.pkg/" "$res/distribution.xml" > "$work/distribution.xml"
productbuild --distribution "$work/distribution.xml" --resources "$work/resources" --package-path "$work" \
    "${sign[@]}" "$out"
if [ -n "${SKYTENDER_SIGN_PKG:-}" ] && [ -n "${SKYTENDER_NOTARY_PROFILE:-}" ]; then
    xcrun notarytool submit "$out" --keychain-profile "$SKYTENDER_NOTARY_PROFILE" \
        --wait --output-format json > "$work/notary-pkg.json"
    status=$(sed -n 's/.*"status" *: *"\([^"]*\)".*/\1/p' "$work/notary-pkg.json")
    subid=$(sed -n 's/.*"id" *: *"\([^"]*\)".*/\1/p' "$work/notary-pkg.json")
    echo "Package notarization: ${status:-unknown} (ID $subid)"
    if [ "$status" != "Accepted" ]; then
        [ -n "$subid" ] && xcrun notarytool log "$subid" --keychain-profile "$SKYTENDER_NOTARY_PROFILE" >&2
        echo "ERROR: Apple did not notarize the package." >&2
        exit 1
    fi
    xcrun stapler staple "$out"
    spctl -a -vv -t install "$out"
elif [ -z "${SKYTENDER_SIGN_PKG:-}" ]; then
    echo "WARNING: .pkg is unsigned – after a download Gatekeeper blocks the double-click;"
    echo "         install on your own machines with 'sudo installer -pkg $out -target /'."
fi
# Checksum only after stapling: stapler writes the ticket into the .pkg.
(cd dist && shasum -a 256 "$(basename "$out")" > "$(basename "$out").sha256" && cat "$(basename "$out").sha256")
echo "$out"
