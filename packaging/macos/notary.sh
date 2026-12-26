# Shared by build-pkg.sh and build-app.sh. See packaging/README.md for setup.
notary_init() {
    # Honor the old explicit opt-out so local builds don't start uploading to Apple.
    local default=1
    if [ -z "${SKYTENDER_NOTARY_PROFILE-unset}" ]; then
        default=0
    fi
    SKYTENDER_NOTARIZE=${SKYTENDER_NOTARIZE-$default}
    case "$SKYTENDER_NOTARIZE" in
        0) return 0 ;;
        1) ;;
        *) echo "ERROR: SKYTENDER_NOTARIZE must be 0 or 1." >&2; return 1 ;;
    esac

    # Use one complete set of credentials. Never mix CI and local team keys.
    local config="$HOME/.config/skytender/notary.env"
    if [ -f "$config" ] && [ -z "${SKYTENDER_NOTARY_KEY+x}" ] &&
        [ -z "${SKYTENDER_NOTARY_KEY_ID+x}" ] && [ -z "${SKYTENDER_NOTARY_ISSUER+x}" ]; then
        source "$config"
    fi
    if [ -z "${SKYTENDER_NOTARY_KEY:-}" ] || [ -z "${SKYTENDER_NOTARY_KEY_ID:-}" ] || [ -z "${SKYTENDER_NOTARY_ISSUER:-}" ]; then
        echo "ERROR: Set SKYTENDER_NOTARY_KEY, SKYTENDER_NOTARY_KEY_ID and SKYTENDER_NOTARY_ISSUER in $config or the environment." >&2
        echo "For local builds without notarization, set SKYTENDER_NOTARIZE=0." >&2
        return 1
    fi
    if [ ! -f "$SKYTENDER_NOTARY_KEY" ] || [ ! -r "$SKYTENDER_NOTARY_KEY" ]; then
        echo "ERROR: SKYTENDER_NOTARY_KEY must point to a readable App Store Connect .p8 file." >&2
        return 1
    fi
    export SKYTENDER_NOTARY_KEY SKYTENDER_NOTARY_KEY_ID SKYTENDER_NOTARY_ISSUER
}

notarize() {
    local file=$1 result=$2 status subid rc=0
    local auth=(--key "$SKYTENDER_NOTARY_KEY" --key-id "$SKYTENDER_NOTARY_KEY_ID" --issuer "$SKYTENDER_NOTARY_ISSUER")
    # Even on failure the response may contain a submission ID for the rejection log.
    xcrun notarytool submit "$file" "${auth[@]}" --wait --output-format json > "$result" || rc=$?
    if ! status=$(plutil -extract status raw "$result") || ! subid=$(plutil -extract id raw "$result"); then
        echo "ERROR: No valid notarization result for $(basename "$file")." >&2
        return 1
    fi
    echo "Notarization ($(basename "$file")): $status (ID $subid)"
    if [ "$status" != Accepted ]; then
        echo "ERROR: Apple did not notarize $(basename "$file")." >&2
        xcrun notarytool log "$subid" "${auth[@]}" >&2
        return 1
    fi
    return "$rc"
}
