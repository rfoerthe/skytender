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
# Output: dist/skytender-<version>.pkg and dist/skytender-uninstall-<version>.pkg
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
# Payload of the core component (command, docs, uninstaller, server plist template) and of the
# "Agent" choice (its launchd job); the "Server" choice has no files, only its script.
pkgroot="$work/root"
agentroot="$work/agent-root"
install -d "$pkgroot/usr/local/bin" "$pkgroot/usr/local/share/skytender" "$agentroot/Library/LaunchDaemons"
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

install -m644 packaging/macos/de.skytender.agent.plist "$agentroot/Library/LaunchDaemons/"
install -m644 packaging/macos/de.skytender.server.plist "$pkgroot/usr/local/share/skytender/"
install -m755 packaging/macos/uninstall.sh "$pkgroot/usr/local/share/skytender/"
install -m644 packaging/README.md docs/ROLLOUT.md "$pkgroot/usr/local/share/skytender/"

# No extended attributes (otherwise ._* files end up in the package). The com.apple.provenance
# attribute set by macOS can't be removed; it turns back into an attribute on install,
# no ._ files are created.
xattr -cr "$pkgroot" "$agentroot"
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
# productbuild wraps component packages with a distribution (choices, pages, background) into
# a product archive; only that outer package is signed, then notarized and stapled.
# product DIR(with distribution.xml, resources/, components/) OUT
product() {
    local dir=$1 out=$2 status subid
    productbuild --distribution "$dir/distribution.xml" --resources "$dir/resources" \
        --package-path "$dir/components" "${sign[@]}" "$out"
    if [ -n "${SKYTENDER_SIGN_PKG:-}" ] && [ -n "${SKYTENDER_NOTARY_PROFILE:-}" ]; then
        xcrun notarytool submit "$out" --keychain-profile "$SKYTENDER_NOTARY_PROFILE" \
            --wait --output-format json > "$dir/notary-pkg.json"
        status=$(sed -n 's/.*"status" *: *"\([^"]*\)".*/\1/p' "$dir/notary-pkg.json")
        subid=$(sed -n 's/.*"id" *: *"\([^"]*\)".*/\1/p' "$dir/notary-pkg.json")
        echo "Package notarization ($(basename "$out")): ${status:-unknown} (ID $subid)"
        if [ "$status" != "Accepted" ]; then
            [ -n "$subid" ] && xcrun notarytool log "$subid" --keychain-profile "$SKYTENDER_NOTARY_PROFILE" >&2
            echo "ERROR: Apple did not notarize $(basename "$out")." >&2
            exit 1
        fi
        xcrun stapler staple "$out"
        spctl -a -vv -t install "$out"
    elif [ -z "${SKYTENDER_SIGN_PKG:-}" ]; then
        echo "WARNING: $out is unsigned – after a download Gatekeeper blocks the double-click;"
        echo "         install on your own machines with 'sudo installer -pkg $out -target /'."
    fi
    # Checksum only after stapling: stapler writes the ticket into the .pkg.
    (cd "$(dirname "$out")" && shasum -a 256 "$(basename "$out")" > "$(basename "$out").sha256" \
        && cat "$(basename "$out").sha256")
}

# Installer: three component packages (command, "Agent", "Server"; see resources/distribution.xml)
# with the choices on the Installation Type page, the Skytender mark as background, a welcome page
# and a closing page with the next steps (packaging/macos/resources/).
scripts=packaging/macos/scripts
res=packaging/macos/resources
inst="$work/installer"
install -d "$inst/components" "$inst/resources"
pkgbuild --root "$pkgroot" --scripts "$scripts/core" --identifier de.skytender.pkg \
    --version "$version" --install-location / "$inst/components/skytender-core.pkg"
pkgbuild --root "$agentroot" --scripts "$scripts/agent" --identifier de.skytender.agent.pkg \
    --version "$version" --install-location / "$inst/components/skytender-agent.pkg"
pkgbuild --nopayload --scripts "$scripts/server" --identifier de.skytender.server.pkg \
    --version "$version" "$inst/components/skytender-server.pkg"
install -m644 "$res/background.tiff" "$res/welcome.html" "$res/conclusion.html" "$inst/resources/"
sed -e "s/@VERSION@/$version/" "$res/distribution.xml" > "$inst/distribution.xml"
product "$inst" "$out"

# Uninstaller: no files, only scripts (packaging/macos/uninstaller/). The choices "Remove agent",
# "Remove server" and "Also delete configuration and data" each leave a flag; the last component
# runs uninstall.sh with them (see uninstaller/distribution.xml).
un=packaging/macos/uninstaller
uout="dist/skytender-uninstall-$version.pkg"
uni="$work/uninstaller"
install -d "$uni/components" "$uni/resources"
for part in begin agent server purge run; do
    install -d "$uni/scripts-$part"
    install -m755 "$un/scripts/$part" "$uni/scripts-$part/postinstall"
done
install -m755 packaging/macos/uninstall.sh "$uni/scripts-run/"
for part in begin agent server purge run; do
    pkgbuild --nopayload --scripts "$uni/scripts-$part" --identifier "de.skytender.uninstall.$part" \
        --version "$version" "$uni/components/skytender-uninstall-$part.pkg"
done
install -m644 "$res/background.tiff" "$un/welcome.html" "$un/conclusion.html" "$uni/resources/"
sed -e "s/@VERSION@/$version/" "$un/distribution.xml" > "$uni/distribution.xml"
product "$uni" "$uout"
echo "$out"
echo "$uout"
