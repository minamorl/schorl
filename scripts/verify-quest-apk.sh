#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C

if [[ $# != 1 ]]; then
    echo 'Usage: verify-quest-apk.sh APK' >&2
    exit 2
fi

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
: "${sdk:?Set ANDROID_HOME to the Android SDK}"
tools="$sdk/build-tools/35.0.0"
apk=$(realpath -e -- "$1")
expected=$(<"$root/quest-client/apk-signer.sha256")
[[ $expected =~ ^[0-9a-f]{64}$ ]] || { echo 'Invalid Schorl APK certificate pin' >&2; exit 1; }

check_signer() {
    local legacy=$1 report actual
    shift
    if ! report=$("$tools/apksigner" verify --verbose --print-certs "$@" "$apk"); then
        echo 'APK signature verification failed' >&2
        return 1
    fi
    if ! awk -v legacy="$legacy" '
        /^Number of signers:/ { counts++; one = ($0 == "Number of signers: 1") }
        / certificate SHA-256 digest:/ {
            digests++
            primary = ($0 ~ /^Signer #1 certificate SHA-256 digest: /)
        }
        /^Verified using v3\.1 scheme.*: true$/ { unexpected = 1 }
        /^WARNING:/ {
            # A verifier capped at API 27 reports the v3 scheme reference in v2 as unknown.
            if (!(legacy && $0 == "WARNING: APK Signature Scheme v2 signer #1: APK Signature Scheme v2 signer: 0 references unknown APK signature scheme ID: 3")) {
                unexpected = 1
            }
        }
        END { exit !(counts == 1 && one && digests == 1 && primary && !unexpected) }
    ' <<<"$report"; then
        echo 'APK must have exactly one signer and no additional signing certificates' >&2
        return 1
    fi
    actual=$(sed -n 's/^Signer #1 certificate SHA-256 digest: //p' <<<"$report")
    if [[ $actual != "$expected" ]]; then
        printf 'APK signer SHA-256 mismatch (expected %s, got %s)\n' "$expected" "$actual" >&2
        return 1
    fi
}

check_signer 0 -Werr
# Android 9+ may skip v2 in favor of v3. Check v2 separately to catch extra
# signers and to require the same certificate across both platform ranges.
check_signer 1 --min-sdk-version 24 --max-sdk-version 27

# Neither verification range uses v1 when a v2 block is present.
entries=$(unzip -Z1 "$apk")
if awk 'toupper($0) ~ /^META-INF\/(SIG-[^/]+|[^/]+\.(SF|RSA|DSA|EC))$/ { found = 1 }
        END { exit !found }' <<<"$entries"; then
    echo 'APK must not contain additional JAR signature entries' >&2
    exit 1
fi

package=$("$tools/aapt2" dump packagename "$apk")
if [[ $package != dev.minamorl.schorl.quest ]]; then
    printf 'Unexpected APK package: %s\n' "$package" >&2
    exit 1
fi
printf 'Verified %s APK; single signer SHA-256 %s\n' "$package" "$expected"
