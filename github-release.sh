#!/bin/zsh
# ---------------------------------------------------------------------------
# skytender – publishes the packages in dist/ as a GitHub release.
#
# Finds the packages in dist/ that have a .sha256 file next to them (macOS .dmg and .pkg,
# Arch .pkg.tar.zst, Debian .deb), groups them by version and lets you pick a
# version and then its packages. Verifies checksums, plus signature and
# notarization for the macOS package and the package metadata for Arch and
# Debian. Creates the tag v<version> and the release with the packages, the
# .sha256 files and the notes from CHANGELOG.md. The release is created as a
# draft first and only published once GitHub reports the same SHA-256 for
# every file – this also works with immutable releases.
#
# Workflow:  ./build-all.sh  →  ./github-release.sh
#
# Requirements: GitHub CLI (gh), logged in with write access to the repo.
# A macOS package must be signed and notarized (build-pkg.sh with an App Store Connect team key).
#
# If the tag doesn't exist yet, HEAD gets tagged: the working tree must be
# clean, HEAD must already be pushed, and Cargo.toml and CHANGELOG.md must
# carry the packages' version, with a dated changelog entry.
#
# Options:
#   --dry-run   run all checks and show what would happen
#   --yes       publish without asking
#
# Environment variables:
#   GIT_REMOTE   remote for the tag and release (default: origin)
#   GITHUB_REPO  owner/name of the repo (default: derived from GIT_REMOTE)
#   SKYTENDER_DIST directory containing the packages (default: dist)
# ---------------------------------------------------------------------------
set -euo pipefail
umask 022
cd "$(dirname "$0")"

DRY_RUN=0
ASSUME_YES=0
for arg in "$@"; do
    case "$arg" in
        --dry-run) DRY_RUN=1 ;;
        --yes)     ASSUME_YES=1 ;;
        -h|--help) sed -n '3,31p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "✗ Unknown option: $arg" >&2; exit 2 ;;
    esac
done

NAME="skytender"        # package and binary name
PRODUCT="Skytender"     # display name in release titles and tag messages
DIST="${SKYTENDER_DIST:-dist}"
CHANGELOG="CHANGELOG.md"
GIT_REMOTE="${GIT_REMOTE:-origin}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
trap 'exit 1' INT TERM HUP

die() { echo "✗ $*" >&2; exit 1; }

# ── Preflight ────────────────────────────────────────────────────────────────
[[ "$(uname)" == "Darwin" ]] || die "github-release.sh only runs on macOS (needed to verify the .pkg)."
command -v gh >/dev/null 2>&1 || die "GitHub CLI is not installed: brew install gh"
gh auth status >/dev/null 2>&1 || die "GitHub CLI is not logged in: gh auth login"
git remote get-url "$GIT_REMOTE" >/dev/null 2>&1 || die "No git remote \"$GIT_REMOTE\"."

REPO="${GITHUB_REPO:-}"
if [[ -z "$REPO" ]]; then
    REPO="$(git remote get-url "$GIT_REMOTE" | sed -E 's#^(git@[^:]+:|ssh://[^/]+/|https?://[^/]+/)##; s#\.git$##')"
fi
[[ "$REPO" == */* ]] || die "Can't derive owner/name from remote \"$GIT_REMOTE\"; set GITHUB_REPO."

# ── Find packages ────────────────────────────────────────────────────────────
# Per package: file, version, revision (empty for macOS), platform (macos/arch/debian),
# architecture, description. Parallel arrays, indexed 1…n.
P_FILE=(); P_VER=(); P_REV=(); P_PLAT=(); P_ARCH=(); P_DESC=()
SKIPPED=()
describe() {
    case "$1/$2" in
        macos/app)       echo "macOS installer app for Apple Silicon (arm64)" ;;
        macos/arm64)     echo "macOS package for Terminal on Apple Silicon (arm64)" ;;
        arch/x86_64)     echo "Arch Linux/EndeavourOS (x86_64)" ;;
        arch/aarch64)    echo "Arch Linux ARM (aarch64)" ;;
        debian/amd64)    echo "Debian/Ubuntu (x86_64, static binary)" ;;
        debian/arm64)    echo "Debian/Ubuntu (ARM64, static binary)" ;;
        *)               echo "$1 $2" ;;
    esac
}
for f in $DIST/${NAME}[-_]*(N.om); do
    n="${f:t}"
    [[ "$n" == *.sha256 ]] && continue
    ver="" rev="" plat="" arch=""
    if [[ "$n" =~ "^$NAME-installer-(.+)\.dmg$" ]]; then
        ver="$match[1]" plat=macos arch=app
    elif [[ "$n" =~ "^$NAME-uninstall-(.+)\.pkg$" ]]; then
        continue   # separate uninstaller, only up to 1.3.0
    elif [[ "$n" =~ "^$NAME-(.+)\.pkg$" ]]; then
        ver="$match[1]" plat=macos arch=arm64
    elif [[ "$n" =~ "^$NAME-(.+)-([0-9][0-9.]*)-(x86_64|aarch64)\.pkg\.tar\.zst$" ]]; then
        ver="$match[1]" rev="$match[2]" plat=arch arch="$match[3]"
    elif [[ "$n" =~ "^${NAME}_(.+)-([0-9][0-9.]*)_(amd64|arm64)\.deb$" ]]; then
        ver="$match[1]" rev="$match[2]" plat=debian arch="$match[3]"
    elif [[ "$n" =~ "^${NAME}_([0-9][^_-]*)_(amd64|arm64)\.deb$" ]]; then
        ver="$match[1]" plat=debian arch="$match[2]"   # older packages without a Debian revision
    else
        continue
    fi
    if [[ ! -f "$f.sha256" ]]; then
        SKIPPED+=("$n")
        continue
    fi
    P_FILE+=("$f"); P_VER+=("$ver"); P_REV+=("$rev"); P_PLAT+=("$plat"); P_ARCH+=("$arch")
    P_DESC+=("$(describe "$plat" "$arch")")
done
(( ${#P_FILE} )) || die "No packages with a .sha256 in $DIST. Run ./build-all.sh first."

# ── Pick a version ───────────────────────────────────────────────────────────
VERSIONS=(${(u)P_VER})
VERSIONS=(${(On)VERSIONS})    # newest first (numeric sort)
echo "Versions in $DIST:"
for (( v = 1; v <= ${#VERSIONS}; v++ )); do
    parts=()
    for (( i = 1; i <= ${#P_FILE}; i++ )); do
        [[ "$P_VER[$i]" == "$VERSIONS[$v]" ]] && parts+=("$P_PLAT[$i] $P_ARCH[$i]${P_REV[$i]:+ (-$P_REV[$i])}")
    done
    printf '  %d) %-14s %s\n' "$v" "$VERSIONS[$v]" "${(j:, :)parts}"
done
for n in "${SKIPPED[@]}"; do
    printf '  -) %s has no %s, skipped\n' "$n" "$n.sha256"
done

ask_number() {   # $1 question, $2 count → sets REPLY_NUM
    local prompt choice
    if (( $2 == 1 )); then prompt="$1 [1, q to cancel, Enter for 1] "
    else prompt="$1 [1-$2, q to cancel, Enter for 1] "; fi
    REPLY_NUM=""
    while [[ -z "$REPLY_NUM" ]]; do
        printf '%s' "$prompt"
        read -r choice || die "Nothing selected."
        [[ -z "$choice" ]] && choice=1
        case "$choice" in
            q|Q) echo "Cancelled."; exit 0 ;;
            <->) (( choice >= 1 && choice <= $2 )) && REPLY_NUM=$choice ;;
        esac
        [[ -n "$REPLY_NUM" ]] || echo "  Please enter a number from the list."
    done
}
ask_number "Which version?" ${#VERSIONS}
VERSION="$VERSIONS[$REPLY_NUM]"

# ── Pick packages ────────────────────────────────────────────────────────────
IDX=()
for (( i = 1; i <= ${#P_FILE}; i++ )); do
    [[ "$P_VER[$i]" == "$VERSION" ]] && IDX+=($i)
done
# Default: the highest revision per platform and architecture.
typeset -A BEST
for i in $IDX; do
    key="$P_PLAT[$i]/$P_ARCH[$i]"
    if [[ -z "${BEST[$key]:-}" ]] || (( ${P_REV[$i]:-0} > ${P_REV[$BEST[$key]]:-0} )); then
        BEST[$key]=$i
    fi
done
DEFAULT=(${(on)${(v)BEST}})

echo
echo "Packages for $VERSION (* = default):"
for (( k = 1; k <= ${#IDX}; k++ )); do
    i=$IDX[$k]
    f="$P_FILE[$i]"
    mark=" "; (( ${DEFAULT[(Ie)$i]} )) && mark="*"
    printf ' %s%2d) %-40s %-44s %3d MB  %s\n' "$mark" "$k" "${f:t}" "$P_DESC[$i]" \
        $(( $(stat -f %z "$f") / 1048576 )) "$(stat -f '%Sm' -t '%Y-%m-%d %H:%M' "$f")"
done
SEL=()
while (( ! ${#SEL} )); do
    printf 'Which packages? [space-separated numbers, Enter for *, q to cancel] '
    read -r CHOICE || die "No packages selected."
    case "$CHOICE" in
        q|Q) echo "Cancelled."; exit 0 ;;
        "") SEL=($DEFAULT) ;;
        *)
            ok=1; picked=()
            for c in ${=CHOICE}; do
                if [[ "$c" == <-> ]] && (( c >= 1 && c <= ${#IDX} )); then picked+=($IDX[$c]); else ok=0; fi
            done
            if (( ! ok )); then echo "  Please enter numbers from the list."; continue; fi
            picked=(${(u)picked})
            typeset -A seen; seen=(); dup=""
            for i in $picked; do
                key="$P_PLAT[$i]/$P_ARCH[$i]"
                [[ -n "${seen[$key]:-}" ]] && dup="$P_DESC[$i]"
                seen[$key]=1
            done
            if [[ -n "$dup" ]]; then echo "  Two packages selected for $dup; pick only one."; continue; fi
            SEL=($picked) ;;
    esac
done

# ── Verify packages ──────────────────────────────────────────────────────────
MAC_SIGNER=""
check_sha() {   # $1 package
    local f="$1" n="${1:t}" line sha
    line="$(<"$f.sha256")"
    sha="${line%% *}"
    [[ "$sha" =~ ^[0-9a-f]{64}$ && "${line##* }" == "$n" ]] || die "$n.sha256 doesn't contain a SHA-256 for $n."
    ( cd "${f:h}" && shasum -a 256 -c "$n.sha256" >/dev/null ) || die "$n doesn't match $n.sha256."
}
check_app() {   # $1 disk image with the installer app
    local f="$1" n="${1:t}" mnt="$WORK/mnt" app spctl err=""
    xcrun stapler validate "$f" >/dev/null 2>&1 \
        || die "$n has no stapled notarization ticket. Run packaging/macos/build-pkg.sh with an App Store Connect team key."
    spctl="$(spctl -a -vv -t open --context context:primary-signature "$f" 2>&1 || true)"
    [[ "$spctl" == *"source=Notarized Developer ID"* ]] || die "Gatekeeper rejects $n: $spctl"
    mkdir -p "$mnt"
    hdiutil attach -quiet -nobrowse -readonly -mountpoint "$mnt" "$f" || die "Can't open $n."
    app="$mnt/Skytender Installer.app"
    # Collect the first problem, so the image is always detached before the script ends
    if ! codesign --verify --strict --deep "$app" 2>/dev/null; then
        err="The app in $n doesn't have a valid signature."
    elif [[ "$(lipo -archs "$app/Contents/MacOS/SkytenderInstaller")" != arm64 ||
            "$(lipo -archs "$app/Contents/Helpers/SetupHelper")" != arm64 ]]; then
        err="The installer app and SetupHelper in $n must be arm64 only."
    elif [[ "$(/usr/libexec/PlistBuddy -c 'Print CFBundleShortVersionString' "$app/Contents/Info.plist")" != "$VERSION" ]]; then
        err="The app in $n doesn't have version $VERSION."
    elif ! cmp -s "$app/Contents/Resources/skytender.pkg" "$DIST/$NAME-$VERSION.pkg"; then
        err="The app in $n carries a different package than $NAME-$VERSION.pkg; run build-pkg.sh again."
    fi
    hdiutil detach -quiet "$mnt" || true
    [[ -z "$err" ]] || die "$err"
}
check_macos() {   # $1 package
    local f="$1" n="${1:t}" sig spctl d="$WORK/pkg" bin pv
    sig="$(pkgutil --check-signature "$f" 2>&1 || true)"
    [[ "$sig" == *"Developer ID Installer"* ]] || die "$n isn't signed with a Developer ID Installer certificate."
    xcrun stapler validate "$f" >/dev/null 2>&1 \
        || die "$n has no stapled notarization ticket. Run packaging/macos/build-pkg.sh with an App Store Connect team key."
    spctl="$(spctl -a -vv -t install "$f" 2>&1 || true)"
    [[ "$spctl" == *"source=Notarized Developer ID"* ]] || die "Gatekeeper rejects $n: $spctl"
    MAC_SIGNER="$(sed -n 's/^origin=//p' <<< "$spctl")"
    rm -rf "$d"
    pkgutil --expand-full "$f" "$d" >/dev/null || die "Can't expand $n."
    # Product archive: the command is in the core component package (see packaging/macos/build-pkg.sh)
    pv="$(sed -n 's/.*<pkg-info[^>]* version="\([^"]*\)".*/\1/p' "$d/skytender-core.pkg/PackageInfo" | head -n1)"
    [[ "$pv" == "$VERSION" ]] || die "$n has package version ${pv:-?}, expected $VERSION."
    bin="$d/skytender-core.pkg/Payload/usr/local/bin/$NAME"
    [[ -f "$bin" ]] || die "$n doesn't contain /usr/local/bin/$NAME."
    codesign --verify --strict "$bin" 2>/dev/null || die "The binary in $n doesn't have a valid signature."
    # Capture the output first: grep -q in a pipe would make codesign fail under pipefail.
    sig="$(codesign -dvv "$bin" 2>&1 || true)"
    [[ "$sig" == *$'\n'"Authority=Developer ID Application"* ]] \
        || die "The binary in $n isn't signed with a Developer ID Application certificate."
    [[ "$(lipo -archs "$bin")" == arm64 ]] || die "The binary in $n must be arm64 only."
    [[ "$("$bin" --version 2>/dev/null)" == "$NAME $VERSION" ]] \
        || die "The binary in $n doesn't report \"$NAME $VERSION\"."
}
check_arch() {   # $1 package, $2 revision, $3 architecture
    local n="${1:t}" info
    info="$(tar -xOf "$1" .PKGINFO 2>/dev/null)" || die "$n has no .PKGINFO."
    [[ "$(sed -n 's/^pkgname = //p' <<< "$info")" == "$NAME" ]] || die "$n isn't a $NAME package."
    [[ "$(sed -n 's/^pkgver = //p' <<< "$info")" == "$VERSION-$2" ]] \
        || die "$n has pkgver $(sed -n 's/^pkgver = //p' <<< "$info"), expected $VERSION-$2."
    [[ "$(sed -n 's/^arch = //p' <<< "$info")" == "$3" ]] || die "$n isn't built for $3."
}
check_debian() {   # $1 package, $2 revision (empty: none), $3 architecture
    local n="${1:t}" ctl want="$VERSION${2:+-$2}"
    ctl="$(tar -xOf "$1" control.tar.gz 2>/dev/null | tar -xzOf - ./control 2>/dev/null)" \
        || die "$n has no readable control file."
    [[ "$(sed -n 's/^Package: //p' <<< "$ctl")" == "$NAME" ]] || die "$n isn't a $NAME package."
    [[ "$(sed -n 's/^Version: //p' <<< "$ctl")" == "$want" ]] \
        || die "$n has version $(sed -n 's/^Version: //p' <<< "$ctl"), expected $want."
    [[ "$(sed -n 's/^Architecture: //p' <<< "$ctl")" == "$3" ]] || die "$n isn't built for $3."
}
echo
for i in $SEL; do
    echo "▸ Checking ${P_FILE[$i]:t} …"
    check_sha "$P_FILE[$i]"
    case "$P_PLAT[$i]" in
        macos)
            # The disk image carries the same package, even when only the DMG is selected.
            if [[ -z "$MAC_SIGNER" ]]; then check_macos "$DIST/$NAME-$VERSION.pkg"; fi
            if [[ "$P_ARCH[$i]" == app ]]; then check_app "$P_FILE[$i]"; fi ;;
        arch)   check_arch   "$P_FILE[$i]" "$P_REV[$i]" "$P_ARCH[$i]" ;;
        debian) check_debian "$P_FILE[$i]" "$P_REV[$i]" "$P_ARCH[$i]" ;;
    esac
done

TAG="v$VERSION"
PRERELEASE=0
[[ "$VERSION" == *-* ]] && PRERELEASE=1   # e.g. 0.2.0-beta.1

# ── Tag ──────────────────────────────────────────────────────────────────────
echo "▸ Checking tag $TAG …"
git fetch -q "$GIT_REMOTE"
REMOTE_TAG_COMMIT="$(git ls-remote --tags "$GIT_REMOTE" "refs/tags/$TAG^{}" | cut -f1)"
[[ -n "$REMOTE_TAG_COMMIT" ]] || REMOTE_TAG_COMMIT="$(git ls-remote --tags "$GIT_REMOTE" "refs/tags/$TAG" | cut -f1)"
LOCAL_TAG_COMMIT="$(git rev-parse -q --verify "refs/tags/$TAG^{commit}" 2>/dev/null || true)"

CREATE_TAG=0
PUSH_TAG=0
if [[ -n "$REMOTE_TAG_COMMIT" ]]; then
    if [[ -z "$LOCAL_TAG_COMMIT" ]]; then
        git fetch -q "$GIT_REMOTE" "refs/tags/$TAG:refs/tags/$TAG"
        LOCAL_TAG_COMMIT="$(git rev-parse "refs/tags/$TAG^{commit}")"
    fi
    [[ "$LOCAL_TAG_COMMIT" == "$REMOTE_TAG_COMMIT" ]] \
        || die "The local tag $TAG and the one on $GIT_REMOTE point to different commits."
    TAG_COMMIT="$REMOTE_TAG_COMMIT"
elif [[ -n "$LOCAL_TAG_COMMIT" ]]; then
    TAG_COMMIT="$LOCAL_TAG_COMMIT"
    PUSH_TAG=1
else
    [[ -z "$(git status --porcelain)" ]] || die "The working tree has uncommitted changes; commit them first."
    TAG_COMMIT="$(git rev-parse HEAD)"
    CREATE_TAG=1
    PUSH_TAG=1
fi

[[ -n "$(git branch -r --contains "$TAG_COMMIT" --list "$GIT_REMOTE/*")" ]] \
    || die "Commit ${TAG_COMMIT:0:8} isn't on any branch of $GIT_REMOTE; push it first."
TAG_VERSION="$(git show "$TAG_COMMIT:Cargo.toml" | sed -n 's/^version *= *"\(.*\)"/\1/p' | head -n1)"
[[ "$TAG_VERSION" == "$VERSION" ]] \
    || die "Commit ${TAG_COMMIT:0:8} has version ${TAG_VERSION:-?} in Cargo.toml, but the packages are $VERSION."

git show "$TAG_COMMIT:$CHANGELOG" > "$WORK/changelog.md" 2>/dev/null \
    || die "Commit ${TAG_COMMIT:0:8} has no $CHANGELOG."
grep -Eq "^## \[${VERSION//./\\.}\] - [0-9]{4}-[0-9]{2}-[0-9]{2}" "$WORK/changelog.md" \
    || die "$CHANGELOG in ${TAG_COMMIT:0:8} has no dated entry \"## [$VERSION] - YYYY-MM-DD\"."
NOTES_FILE="$WORK/notes.md"
# The version's section, without the link references at the end of the file. Relative links
# (e.g. docs/ROLLOUT.md) point to the tagged revision in the release.
awk -v hdr="## [$VERSION]" '
    index($0, hdr) == 1 { g = 1; next }
    g && (/^## \[/ || /^\[[^]]+\]: /) { exit }
    g { print }
' "$WORK/changelog.md" \
    | sed -E "s|\]\(([^)#:][^):]*)\)|](https://github.com/$REPO/blob/$TAG/\1)|g" > "$NOTES_FILE"
[[ -n "$(tr -d '[:space:]' < "$NOTES_FILE")" ]] || die "The entry for $VERSION in $CHANGELOG is empty."

{
    echo
    echo "### Packages"
    echo "| File | For |"
    echo "|---|---|"
    for i in $SEL; do
        n="${P_FILE[$i]:t}"
        case "$P_PLAT[$i]" in
            macos)
                if [[ "$P_ARCH[$i]" == app ]]; then
                    echo "| \`$n\` | **$P_DESC[$i]** – signed with Developer ID and notarized by Apple; open it and start Skytender Installer |"
                else
                    echo "| \`$n\` | $P_DESC[$i] – package and binary signed with Developer ID and notarized by Apple; \`sudo installer -pkg $n -target /\`, e.g. over SSH |"
                fi ;;
            arch)  echo "| \`$n\` | $P_DESC[$i]; \`sudo pacman -U $n\` |" ;;
            *)     echo "| \`$n\` | $P_DESC[$i]; \`sudo apt install ./$n\` |" ;;
        esac
    done
    echo
    echo "Each package comes with a \`.sha256\` file. Installation and rollout: [docs/ROLLOUT.md](https://github.com/$REPO/blob/$TAG/docs/ROLLOUT.md)."
} >> "$NOTES_FILE"

# ── Release ──────────────────────────────────────────────────────────────────
EXISTING_DRAFT=0
if RELEASE_STATE="$(gh release view "$TAG" -R "$REPO" --json isDraft --jq '.isDraft' 2>/dev/null)"; then
    [[ "$RELEASE_STATE" == "true" ]] \
        || die "$REPO already has a published release $TAG: https://github.com/$REPO/releases/tag/${TAG//+/%2B}"
    EXISTING_DRAFT=1
fi

FILES=()
for i in $SEL; do FILES+=("$P_FILE[$i]" "$P_FILE[$i].sha256"); done

echo
echo "  Repository:  $REPO"
echo "  Packages:"
for i in $SEL; do
    printf '    %-40s %s\n' "${P_FILE[$i]:t}" "$P_DESC[$i]"
done
[[ -n "$MAC_SIGNER" ]] && echo "  macOS:       signed by $MAC_SIGNER, notarized"
echo "  Tag:         $TAG → ${TAG_COMMIT:0:8} $(git log -1 --format=%s "$TAG_COMMIT")$( (( CREATE_TAG )) && echo ' (new)' || true)"
echo "  Release:     $( (( EXISTING_DRAFT )) && echo 'update existing draft' || echo 'new'), $( (( PRERELEASE )) && echo 'pre-release' || echo 'marked as latest')"
echo "  Notes:"
sed 's/^/    │ /' "$NOTES_FILE"
echo

if (( DRY_RUN )); then
    echo "✓ Dry run: all checks passed, nothing was changed."
    exit 0
fi
if (( ! ASSUME_YES )); then
    printf 'Publish %s to %s? [y/N] ' "$TAG" "$REPO"
    read -r ANSWER || ANSWER=""
    [[ "$ANSWER" == [jJyY]* ]] || { echo "Cancelled."; exit 0; }
fi

if (( CREATE_TAG )); then
    echo "▸ Tagging ${TAG_COMMIT:0:8} as $TAG …"
    git tag -a "$TAG" -m "$PRODUCT $VERSION" "$TAG_COMMIT"
fi
if (( PUSH_TAG )); then
    echo "▸ Pushing $TAG to $GIT_REMOTE …"
    git push -q "$GIT_REMOTE" "refs/tags/$TAG"
fi

TITLE="$PRODUCT $VERSION"
if (( EXISTING_DRAFT )); then
    echo "▸ Uploading to the existing draft …"
    gh release upload "$TAG" "${FILES[@]}" -R "$REPO" --clobber
    gh release edit "$TAG" -R "$REPO" --title "$TITLE" --notes-file "$NOTES_FILE" >/dev/null
else
    echo "▸ Creating the release draft and uploading …"
    CREATE_ARGS=("$TAG" "${FILES[@]}" -R "$REPO" --verify-tag --draft --title "$TITLE" --notes-file "$NOTES_FILE")
    (( PRERELEASE )) && CREATE_ARGS+=(--prerelease)
    gh release create "${CREATE_ARGS[@]}" >/dev/null
fi

echo "▸ Verifying the uploaded files …"
RELEASE_ID="$(gh release view "$TAG" -R "$REPO" --json databaseId --jq '.databaseId')"
gh api "repos/$REPO/releases/$RELEASE_ID/assets" --paginate --jq '.[] | [.name, .digest] | @tsv' > "$WORK/assets.tsv"
(( $(wc -l < "$WORK/assets.tsv") == ${#FILES} )) \
    || die "The draft contains files other than ${(j:, :)${FILES[@]:t}}; check it on GitHub before publishing."
for file in "${FILES[@]}"; do
    expected="sha256:$(shasum -a 256 "$file" | cut -d' ' -f1)"
    actual="$(awk -F '\t' -v name="${file:t}" '$1 == name { print $2 }' "$WORK/assets.tsv")"
    [[ "$actual" == "$expected" ]] \
        || die "GitHub reports ${actual:-no checksum} for ${file:t}, expected $expected. The release stays a draft."
done

echo "▸ Publishing …"
if (( PRERELEASE )); then
    gh release edit "$TAG" -R "$REPO" --draft=false --prerelease --latest=false >/dev/null
else
    gh release edit "$TAG" -R "$REPO" --draft=false --prerelease=false --latest >/dev/null
fi

echo "✓ Published: $(gh release view "$TAG" -R "$REPO" --json url --jq '.url')"
