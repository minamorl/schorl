#!/usr/bin/env bash
set -euo pipefail

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
sdk=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}
: "${sdk:?Set ANDROID_HOME to the Android SDK}"
tools="$sdk/build-tools/35.0.0"
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT

expect_failure() {
    local message=$1 output
    shift
    if output=$("$@" 2>&1); then
        printf 'Expected rejection: %s\n%s\n' "$message" "$output" >&2
        exit 1
    fi
    if [[ $output != *"$message"* ]]; then
        printf 'Expected rejection for %s, got:\n%s\n' "$message" "$output" >&2
        exit 1
    fi
    printf 'Rejected: %s\n' "$message"
}

build_fixture() {
    local package=$1 apk=$2
    cat > "$scratch/AndroidManifest.xml" <<EOF
<manifest xmlns:android="http://schemas.android.com/apk/res/android" package="$package">
    <uses-sdk android:minSdkVersion="29" android:targetSdkVersion="35" />
    <application android:hasCode="false" />
</manifest>
EOF
    "$tools/aapt2" link -I "$sdk/platforms/android-35/android.jar" \
        --manifest "$scratch/AndroidManifest.xml" -o "$apk"
}

build_fixture dev.minamorl.schorl.quest "$scratch/unsigned.apk"
build_fixture dev.minamorl.schorl.fixture "$scratch/other-package.apk"

for alias in fixture extra; do
    keytool -genkeypair -alias "$alias" -keyalg RSA -keysize 2048 -validity 2 \
        -dname "CN=Schorl $alias test" -storetype PKCS12 -keystore "$scratch/$alias.p12" \
        -storepass fixture-password -keypass fixture-password >/dev/null 2>&1
done

# Exercise the identical commands with an isolated test pin. The production
# verifier has no flag or environment variable to change its expected signer.
mkdir "$scratch/scripts" "$scratch/quest-client"
cp "$root/scripts/"{sign-quest-apk.sh,verify-quest-apk.sh,QuestApkSigningBlock.java} "$scratch/scripts/"
keytool -exportcert -alias fixture -keystore "$scratch/fixture.p12" -storepass fixture-password \
    | sha256sum | cut -d ' ' -f 1 > "$scratch/quest-client/apk-signer.sha256"

export SCHORL_APK_KEYSTORE="$scratch/fixture.p12" SCHORL_APK_KEY_ALIAS=fixture
export SCHORL_APK_STORE_PASSWORD=fixture-password SCHORL_APK_KEY_PASSWORD=fixture-password

signed="$scratch/signed.apk"
expect_failure 'Set SCHORL_APK_KEYSTORE' env -u SCHORL_APK_KEYSTORE \
    bash "$root/scripts/sign-quest-apk.sh" "$scratch/unsigned.apk" "$signed"
expect_failure 'APK signer SHA-256 mismatch' \
    bash "$root/scripts/sign-quest-apk.sh" "$scratch/unsigned.apk" "$signed"
[[ ! -e $signed ]]

bash "$scratch/scripts/sign-quest-apk.sh" "$scratch/unsigned.apk" "$signed"
bash "$scratch/scripts/verify-quest-apk.sh" "$signed"
expect_failure 'APK signer SHA-256 mismatch' bash "$root/scripts/verify-quest-apk.sh" "$signed"
expect_failure 'APK signature verification failed' \
    bash "$root/scripts/verify-quest-apk.sh" "$scratch/unsigned.apk"

"$tools/apksigner" sign --v3-signing-enabled false --v4-signing-enabled false \
    --ks "$scratch/extra.p12" --ks-pass env:SCHORL_APK_STORE_PASSWORD \
    --in "$scratch/unsigned.apk" --out "$scratch/pre-signed.apk"
expect_failure 'APK signer SHA-256 mismatch' \
    bash "$scratch/scripts/verify-quest-apk.sh" "$scratch/pre-signed.apk"
bash "$scratch/scripts/sign-quest-apk.sh" "$scratch/pre-signed.apk" "$scratch/re-signed.apk"

expect_failure 'Unexpected APK package' \
    bash "$scratch/scripts/sign-quest-apk.sh" "$scratch/other-package.apk" "$scratch/other-signed.apk"
[[ ! -e $scratch/other-signed.apk ]]

"$tools/apksigner" sign --v3-signing-enabled false --v4-signing-enabled false \
    --ks "$scratch/fixture.p12" --ks-pass env:SCHORL_APK_STORE_PASSWORD \
    --next-signer --ks "$scratch/extra.p12" --ks-pass env:SCHORL_APK_STORE_PASSWORD \
    --in "$scratch/unsigned.apk" --out "$scratch/multiple.apk"
expect_failure 'APK must have exactly one signer' \
    bash "$scratch/scripts/verify-quest-apk.sh" "$scratch/multiple.apk"

# A v3 APK is rejected even when its single signer matches the pin.
"$tools/apksigner" sign --v3-signing-enabled true --v4-signing-enabled false \
    --ks "$scratch/fixture.p12" --ks-pass env:SCHORL_APK_STORE_PASSWORD \
    --in "$scratch/unsigned.apk" --out "$scratch/v3.apk"
expect_failure 'Unexpected APK signing block entry: 0xf05368c0' \
    bash "$scratch/scripts/verify-quest-apk.sh" "$scratch/v3.apk"

# Both rotation schemes carry a lineage whose current certificate matches the pin.
"$tools/apksigner" rotate --out "$scratch/lineage" \
    --old-signer --ks "$scratch/extra.p12" --ks-pass env:SCHORL_APK_STORE_PASSWORD \
    --new-signer --ks "$scratch/fixture.p12" --ks-pass env:SCHORL_APK_STORE_PASSWORD
for rotation_min_sdk in 28 33; do
    rotated="$scratch/rotated-$rotation_min_sdk.apk"
    "$tools/apksigner" sign --lineage "$scratch/lineage" --rotation-min-sdk-version "$rotation_min_sdk" \
        --v2-signing-enabled true --v4-signing-enabled false \
        --ks "$scratch/extra.p12" --ks-pass env:SCHORL_APK_STORE_PASSWORD \
        --next-signer --ks "$scratch/fixture.p12" --ks-pass env:SCHORL_APK_STORE_PASSWORD \
        --in "$scratch/unsigned.apk" --out "$rotated"
    lineage=$("$tools/apksigner" lineage --in "$rotated" --print-certs)
    grep -Fx "Signer #2 in lineage certificate SHA-256 digest: $(<"$scratch/quest-client/apk-signer.sha256")" <<<"$lineage"
    printf 'Checking rotation from API %s\n' "$rotation_min_sdk"
    expect_failure 'Unexpected APK signing block entry' \
        bash "$scratch/scripts/verify-quest-apk.sh" "$rotated"
done

# Modify the signed ZIP central directory while keeping a readable manifest.
cp "$signed" "$scratch/tampered.apk"
printf 'tampered\n' > "$scratch/tampered.txt"
jar --update --file "$scratch/tampered.apk" -C "$scratch" tampered.txt
expect_failure 'APK signature verification failed' \
    bash "$scratch/scripts/verify-quest-apk.sh" "$scratch/tampered.apk"
