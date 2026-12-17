#!/usr/bin/env bash
set -euo pipefail

# Issue the Schorl Quest 3 LAN pairing material:
#   - a dedicated Schorl CA (self-signed),
#   - the host's TLS server certificate (leaf + CA chain),
#   - the Quest client certificate exported as PKCS#12 for Android KeyChain.
#
# The output directory is host state, never the repository: secrets (CA key,
# host key, client key, PKCS#12) leave only through this directory, and the
# encrypted originals belong in the systemd credstore of each host
# (see docs/quest-lan-pairing.md). The environment file written next to the
# certificates is what `schorl-cockpit.sh up --lan-interface` consumes through
# SCHORL_TLS_ENV_FILE.

if [[ $# != 1 ]]; then
    echo 'Usage: make-quest-lan-tls.sh OUTPUT_DIR' >&2
    exit 2
fi

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
openssl_bin=${SCHORL_LAN_OPENSSL:-openssl}
host_ip=${SCHORL_LAN_HOST_IP:-192.168.11.10}
host_name=${SCHORL_LAN_HOST_NAME:-nixos}
client_name=${SCHORL_LAN_CLIENT_NAME:-schorl-quest}
client_password=${SCHORL_LAN_CLIENT_P12_PASSWORD:-}

if [[ -z "$client_password" ]]; then
    echo 'Set SCHORL_LAN_CLIENT_P12_PASSWORD to the PKCS#12 import password' >&2
    exit 2
fi
command -v "$openssl_bin" >/dev/null || { echo 'openssl is required' >&2; exit 2; }

out=$(realpath -m -- "$1")
if [[ "$out" == "$root" || "$out" == "$root/"* ]]; then
    echo 'Refusing to write LAN TLS material inside the repository' >&2
    exit 2
fi

umask 077
mkdir -p -- "$out"

subject_of() { "$openssl_bin" x509 -in "$1" -noout -subject; }
sha256_of() { "$openssl_bin" x509 -in "$1" -outform DER | sha256sum | cut -d ' ' -f 1; }

# --- CA -------------------------------------------------------------------
"$openssl_bin" req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 \
    -pkeyopt ec_param_enc:named_curve -nodes \
    -keyout "$out/ca.key.pem" -out "$out/ca.crt.pem" \
    -days 3650 -subj '/CN=Schorl LAN Root CA' \
    -addext basicConstraints=critical,CA:TRUE \
    -addext keyUsage=critical,keyCertSign,cRLSign \
    -addext subjectKeyIdentifier=hash >/dev/null 2>&1

# --- host server certificate ----------------------------------------------
"$openssl_bin" req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 \
    -pkeyopt ec_param_enc:named_curve -nodes \
    -keyout "$out/host.key.pem" -out "$out/host.csr.pem" \
    -subj "/CN=$host_name" >/dev/null 2>&1
"$openssl_bin" x509 -req -in "$out/host.csr.pem" \
    -CA "$out/ca.crt.pem" -CAkey "$out/ca.key.pem" -CAcreateserial \
    -out "$out/host.leaf.crt.pem" -days 825 \
    -extfile <(printf 'basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid,issuer\nsubjectAltName=IP:%s,DNS:%s,DNS:%s.local\n' \
        "$host_ip" "$host_name" "$host_name") >/dev/null 2>&1
# schorl-native presents the whole chain from SCHORL_TLS_CERT, and the Quest
# verifies the server against the CA it imported, so the file carries leaf+CA.
cat "$out/host.leaf.crt.pem" "$out/ca.crt.pem" > "$out/host.crt.pem"
rm -f -- "$out/host.csr.pem" "$out/host.leaf.crt.pem" "$out/ca.srl"

# --- Quest client certificate ----------------------------------------------
"$openssl_bin" req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 \
    -pkeyopt ec_param_enc:named_curve -nodes \
    -keyout "$out/quest-client.key.pem" -out "$out/quest-client.csr.pem" \
    -subj "/CN=$client_name" >/dev/null 2>&1
"$openssl_bin" x509 -req -in "$out/quest-client.csr.pem" \
    -CA "$out/ca.crt.pem" -CAkey "$out/ca.key.pem" -CAcreateserial \
    -out "$out/quest-client.crt.pem" -days 825 \
    -extfile <(printf 'basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=clientAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid,issuer\n') >/dev/null 2>&1
rm -f -- "$out/quest-client.csr.pem" "$out/ca.srl"

# --- PKCS#12 for the Android KeyChain import -------------------------------
# Android's cert installer is happiest with the legacy PBES1 container; fall
# back to the OpenSSL 3 default when the legacy provider is unavailable.
p12_args=(pkcs12 -export -in "$out/quest-client.crt.pem" -inkey "$out/quest-client.key.pem"
    -certfile "$out/ca.crt.pem" -name "Schorl Quest LAN"
    -passout env:SCHORL_LAN_CLIENT_P12_PASSWORD)
export SCHORL_LAN_CLIENT_P12_PASSWORD
if ! "$openssl_bin" "${p12_args[@]}" -legacy -out "$out/quest-client.p12" >/dev/null 2>&1; then
    "$openssl_bin" "${p12_args[@]}" -out "$out/quest-client.p12" >/dev/null 2>&1
    echo 'Note: built the PKCS#12 without -legacy (legacy provider unavailable)' >&2
fi

# --- environment file for schorl-cockpit.sh --------------------------------
{
    printf 'SCHORL_TLS_CERT=%s/host.crt.pem\n' "$out"
    printf 'SCHORL_TLS_KEY=%s/host.key.pem\n' "$out"
    printf 'SCHORL_TLS_CLIENT_CA=%s/ca.crt.pem\n' "$out"
} > "$out/schorl-lan.env"

# --- verify before handing anything out ------------------------------------
"$openssl_bin" verify -CAfile "$out/ca.crt.pem" "$out/host.crt.pem" >/dev/null
"$openssl_bin" verify -CAfile "$out/ca.crt.pem" "$out/quest-client.crt.pem" >/dev/null
host_text=$("$openssl_bin" x509 -in "$out/host.crt.pem" -noout -text)
[[ $host_text == *"IP Address:$host_ip"* && $host_text == *"DNS:$host_name"* ]] ||
    { echo 'Host certificate is missing its SAN entries' >&2; exit 1; }
[[ $("$openssl_bin" x509 -in "$out/quest-client.crt.pem" -noout -ext extendedKeyUsage) == *'Client Authentication'* ]] ||
    { echo 'Client certificate is missing the clientAuth EKU' >&2; exit 1; }
[[ $("$openssl_bin" x509 -in "$out/host.crt.pem" -noout -ext extendedKeyUsage 2>/dev/null) == *'Server Authentication'* ]] ||
    { echo 'Host certificate is missing the serverAuth EKU' >&2; exit 1; }
[[ $(grep -c 'BEGIN CERTIFICATE' "$out/host.crt.pem") == 2 ]] ||
    { echo 'SCHORL_TLS_CERT must carry the leaf and the CA' >&2; exit 1; }
p12_read=(pkcs12 -in "$out/quest-client.p12"
    -passin env:SCHORL_LAN_CLIENT_P12_PASSWORD -nokeys -nomacver)
p12_certs=$("$openssl_bin" "${p12_read[@]}" -legacy 2>/dev/null | grep -c 'BEGIN CERTIFICATE' || true)
if [[ $p12_certs != 2 ]]; then
    p12_certs=$("$openssl_bin" "${p12_read[@]}" 2>/dev/null | grep -c 'BEGIN CERTIFICATE' || true)
fi
[[ $p12_certs == 2 ]] ||
    { echo 'PKCS#12 must carry the client certificate and the CA' >&2; exit 1; }
key_matches_leaf() {
    local key=$1 crt=$2
    [[ $("$openssl_bin" pkey -in "$key" -pubout 2>/dev/null | sha256sum | cut -d ' ' -f 1) == \
       $("$openssl_bin" x509 -in "$crt" -noout -pubkey 2>/dev/null | sha256sum | cut -d ' ' -f 1) ]]
}
key_matches_leaf "$out/host.key.pem" "$out/host.crt.pem" ||
    { echo 'Host private key does not match the host certificate leaf' >&2; exit 1; }
key_matches_leaf "$out/quest-client.key.pem" "$out/quest-client.crt.pem" ||
    { echo 'Quest client private key does not match the client certificate' >&2; exit 1; }

chmod 600 -- "$out"/*.pem "$out"/*.p12 "$out"/schorl-lan.env

echo "Schorl LAN TLS material issued in $out"
echo "CA certificate SHA-256: $(sha256_of "$out/ca.crt.pem")"
echo "Host certificate SHA-256: $(sha256_of "$out/host.crt.pem" | head -c 16)…  Subject: $(subject_of "$out/host.crt.pem")"
echo "Client certificate SHA-256: $(sha256_of "$out/quest-client.crt.pem" | head -c 16)…  Subject: $(subject_of "$out/quest-client.crt.pem")"
