#!/usr/bin/env bash
# Sign the standalone CLI before packaging. The module app is handled separately.
set -euo pipefail

source_dir="${1:?usage: $0 <source-dir> <asset-dir> <notices-dir> <signing-identity>}"
asset_dir="${2:?asset directory is required}"
notices_dir="${3:?notices directory is required}"
identity="${4:?Developer ID Application signing identity is required}"

: "${RELEASE_TARGET:?macOS release target is required}"
case "$RELEASE_TARGET" in
    darwin-arm64|darwin-x64) ;;
    *) echo "unsupported macOS release target: $RELEASE_TARGET" >&2; exit 1 ;;
esac

: "${APP_STORE_CONNECT_API_KEY_PATH:?App Store Connect API key path is required}"
: "${APP_STORE_CONNECT_API_KEY_ID:?App Store Connect API key ID is required}"
: "${APP_STORE_CONNECT_API_ISSUER_ID:?App Store Connect API issuer ID is required}"
[[ -r "$APP_STORE_CONNECT_API_KEY_PATH" ]] || { echo "App Store Connect API key is not readable" >&2; exit 1; }

codesign --force --options runtime --timestamp --sign "$identity" "$source_dir/ck-models"
codesign --verify --strict --verbose=2 "$source_dir/ck-models"
python "$(dirname "$0")/assets.py" pack "$source_dir" "$asset_dir" "$RELEASE_TARGET" ck-models \
    --notices "$notices_dir/ck-models/THIRD-PARTY-NOTICES.md"
archive="$asset_dir/ck-models-$RELEASE_TARGET.zip"
result=$(xcrun notarytool submit "$archive" \
    --key "$APP_STORE_CONNECT_API_KEY_PATH" \
    --key-id "$APP_STORE_CONNECT_API_KEY_ID" \
    --issuer "$APP_STORE_CONNECT_API_ISSUER_ID" \
    --output-format json --wait)
printf '%s\n' "$result"
if [[ $(printf '%s\n' "$result" | python -c 'import json, sys; print(json.load(sys.stdin)["status"])') != Accepted ]]; then
    echo "notarization was not accepted for $archive" >&2
    exit 1
fi
# A bare program can't carry a stapled ticket. Gatekeeper can look it up online.
