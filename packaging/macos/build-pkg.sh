#!/usr/bin/env bash
# macOS package: universal binary (arm64 + x86_64), signed and notarized.
#
#   packaging/macos/build-pkg.sh                         # Developer ID + App Store Connect team key
#   SKYTENDER_NOTARIZE=0 packaging/macos/build-pkg.sh    # sign only (ad hoc without Developer ID)
#
# See packaging/README.md for key setup and selecting signing identities.
#
# Output: dist/skytender-<version>.pkg and, with build-app.sh, the installer app
# dist/skytender-installer-<version>.dmg
set -euo pipefail
root="$(cd "$(dirname "$0")/../.." && pwd)"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
cd "$root"
source packaging/macos/notary.sh
notary_init
for t in aarch64-apple-darwin x86_64-apple-darwin; do
    cargo build --release --locked -p skytender --target "$t"
done
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
# Payload of the core component (command, docs, uninstall.sh, server plist template) and of the
# "Agent" choice (its launchd job); the "Server" choice has no files, only its script.
pkgroot="$work/root"
agentroot="$work/agent-root"
install -d "$pkgroot/usr/local/bin" "$pkgroot/usr/local/share/skytender" "$agentroot/Library/LaunchDaemons"
lipo -create -output "$pkgroot/usr/local/bin/skytender" \
    target/aarch64-apple-darwin/release/skytender target/x86_64-apple-darwin/release/skytender
chmod 755 "$pkgroot/usr/local/bin/skytender"
lipo -info "$pkgroot/usr/local/bin/skytender"

# Without SKYTENDER_SIGN_APP: use the only "Developer ID Application" identity available.
# Notarization requires a Developer ID signature.
if [ -z "${SKYTENDER_SIGN_APP:-}" ]; then
    ids=$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/.*"\(Developer ID Application: .*\)"$/\1/p' | sort -u)
    if [ "$(printf '%s' "$ids" | grep -c .)" = 1 ]; then
        SKYTENDER_SIGN_APP=$ids
        echo "Signing with: $SKYTENDER_SIGN_APP"
    elif [ "$SKYTENDER_NOTARIZE" = 1 ]; then
        echo "ERROR: notarization needs a Developer ID signature." >&2
        echo "Set SKYTENDER_SIGN_APP or build ad hoc with SKYTENDER_NOTARIZE=0." >&2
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
    if [ "$SKYTENDER_NOTARIZE" = 1 ]; then
        ditto -c -k --keepParent "$pkgroot/usr/local/bin/skytender" "$work/skytender.zip"
        notarize "$work/skytender.zip" "$work/notary.json"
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
    local dir=$1 out=$2
    productbuild --distribution "$dir/distribution.xml" --resources "$dir/resources" \
        --package-path "$dir/components" "${sign[@]}" "$out"
    if [ -n "${SKYTENDER_SIGN_PKG:-}" ] && [ "$SKYTENDER_NOTARIZE" = 1 ]; then
        notarize "$out" "$dir/notary-pkg.json"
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

# Installer app (install, update, remove) as a disk image; it carries $out
SKYTENDER_SIGN_APP="${SKYTENDER_SIGN_APP:-}" packaging/macos/build-app.sh
echo "$out"
