#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
    echo 'Usage: sign-quest-apk.sh UNSIGNED_APK OUTPUT_APK' >&2
    exit 2
fi

: "${SCHORL_APK_KEYSTORE:?Set SCHORL_APK_KEYSTORE to the external keystore path}"
: "${SCHORL_APK_KEY_ALIAS:?Set SCHORL_APK_KEY_ALIAS}"
: "${SCHORL_APK_STORE_PASSWORD:?Set SCHORL_APK_STORE_PASSWORD}"
: "${SCHORL_APK_KEY_PASSWORD:?Set SCHORL_APK_KEY_PASSWORD}"
sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
: "${sdk:?Set ANDROID_HOME to the Android SDK}"
script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
input=$(realpath -e -- "$1")
output=$(realpath -m -- "$2")
if [[ $input == "$output" ]]; then
    echo 'APK signing requires a separate output path' >&2
    exit 2
fi

umask 077
mkdir -p -- "$(dirname -- "$output")"
scratch=$(mktemp -d "$(dirname -- "$output")/.sign-apk.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT

"$sdk/build-tools/35.0.0/apksigner" sign \
    --ks "$SCHORL_APK_KEYSTORE" --ks-key-alias "$SCHORL_APK_KEY_ALIAS" \
    --ks-pass env:SCHORL_APK_STORE_PASSWORD --key-pass env:SCHORL_APK_KEY_PASSWORD \
    --v1-signing-enabled false --v2-signing-enabled true --v3-signing-enabled true \
    --v4-signing-enabled false --in "$input" --out "$scratch/signed.apk"

env -u SCHORL_APK_KEYSTORE -u SCHORL_APK_KEY_ALIAS \
    -u SCHORL_APK_STORE_PASSWORD -u SCHORL_APK_KEY_PASSWORD \
    bash "$script_dir/verify-quest-apk.sh" "$scratch/signed.apk"
mv -fT -- "$scratch/signed.apk" "$output"
