#!/usr/bin/env bash
set -euo pipefail

# Issue the Schorl Quest 3 LAN pairing material from the house PKI:
#   - with SCHORL_LAN_INTERMEDIATE_CERT/KEY set, the host and Quest leaf
#     certificates are signed by the given Schorl LAN intermediate CA
#     (stacks/house-pki in the machines repository issues it from the
#     Minamorl Home Root CA) and every chain carries the full path to the
#     self-signed root, which is what the Quest app's LanTls anchoring needs.
#   - otherwise a standalone Schorl CA is created (tests and sandboxes).
#
# The output directory is host state, never the repository: secrets (the
# intermediate key while signing, host key, client key, PKCS#12) leave only
# through this directory, and the encrypted originals belong in the systemd
# credstore of each host (see docs/quest-lan-pairing.md). The environment file
# written next to the certificates is what `schorl-cockpit.sh up
# --lan-interface` consumes through SCHORL_TLS_ENV_FILE. The host trusts only
# the Schorl intermediate for client certificates, so the LAN admission scope
# is the Schorl subtree alone.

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
house_root_cert=${SCHORL_LAN_ROOT_CERT:-/etc/house-pki/house-root-ca.crt}
intermediate_cert=${SCHORL_LAN_INTERMEDIATE_CERT:-}
intermediate_key=${SCHORL_LAN_INTERMEDIATE_KEY:-}

if [[ -z "$client_password" ]]; then
    echo 'Set SCHORL_LAN_CLIENT_P12_PASSWORD to the PKCS#12 import password' >&2
    exit 2
fi
command -v "$openssl_bin" >/dev/null || { echo 'openssl is required' >&2; exit 2; }
if [[ ( -n "$intermediate_cert" && -z "$intermediate_key" ) || ( -z "$intermediate_cert" && -n "$intermediate_key" ) ]]; then
    echo 'Set both SCHORL_LAN_INTERMEDIATE_CERT and SCHORL_LAN_INTERMEDIATE_KEY' >&2
    exit 2
fi

out=$(realpath -m -- "$1")
if [[ "$out" == "$root" || "$out" == "$root/"* ]]; then
    echo 'Refusing to write LAN TLS material inside the repository' >&2
    exit 2
fi

umask 077
mkdir -p -- "$out"

sha256_of() { "$openssl_bin" x509 -in "$1" -outform DER | sha256sum | cut -d ' ' -f 1; }
chain_cert_count() { grep -c 'BEGIN CERTIFICATE' "$1"; }
leaf_serial() { printf '0x%s' "$("$openssl_bin" rand -hex 16)"; }

if [[ -n "$intermediate_cert" ]]; then
    # --- house PKI mode: the intermediate was issued by the machines stack ---
    [[ -f "$house_root_cert" && -f "$intermediate_cert" && -f "$intermediate_key" ]] || {
        echo "House PKI material is missing (root: $house_root_cert, intermediate: $intermediate_cert)" >&2
        exit 2
    }
    "$openssl_bin" verify -CAfile "$house_root_cert" "$intermediate_cert" >/dev/null ||
        { echo 'The intermediate does not chain to the house root CA' >&2; exit 2; }
    issuer_cert=$intermediate_cert
    issuer_key=$intermediate_key
    chain_tail="$intermediate_cert $house_root_cert"
    host_chain_count=3
    p12_chain_count=3
    client_ca=$intermediate_cert
else
    # --- standalone mode: create a throwaway Schorl CA -----------------------
    "$openssl_bin" req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 \
        -pkeyopt ec_param_enc:named_curve -nodes \
        -keyout "$out/ca.key.pem" -out "$out/ca.crt.pem" \
        -days 3650 -subj '/CN=Schorl LAN Root CA' \
        -addext basicConstraints=critical,CA:TRUE \
        -addext keyUsage=critical,keyCertSign,cRLSign \
        -addext subjectKeyIdentifier=hash >/dev/null
    issuer_cert="$out/ca.crt.pem"
    issuer_key="$out/ca.key.pem"
    chain_tail="$out/ca.crt.pem"
    host_chain_count=2
    p12_chain_count=2
    client_ca="$out/ca.crt.pem"
fi

# --- host server certificate ----------------------------------------------
"$openssl_bin" req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 \
    -pkeyopt ec_param_enc:named_curve -nodes \
    -keyout "$out/host.key.pem" -out "$out/host.csr.pem" \
    -subj "/CN=$host_name" >/dev/null
"$openssl_bin" x509 -req -in "$out/host.csr.pem" \
    -CA "$issuer_cert" -CAkey "$issuer_key" -set_serial "$(leaf_serial)" \
    -out "$out/host.leaf.crt.pem" -days 825 \
    -extfile <(printf 'basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid,issuer\nsubjectAltName=IP:%s,DNS:%s,DNS:%s.local\n' \
        "$host_ip" "$host_name" "$host_name") >/dev/null
# schorl-native presents the whole chain from SCHORL_TLS_CERT, and the Quest
# anchors the self-signed root at the end of the chain, so the file carries
# leaf, intermediate and root (or leaf and CA in standalone mode).
cat "$out/host.leaf.crt.pem" $chain_tail > "$out/host.crt.pem"
rm -f -- "$out/host.csr.pem" "$out/host.leaf.crt.pem"

# --- Quest client certificate ----------------------------------------------
"$openssl_bin" req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 \
    -pkeyopt ec_param_enc:named_curve -nodes \
    -keyout "$out/quest-client.key.pem" -out "$out/quest-client.csr.pem" \
    -subj "/CN=$client_name" >/dev/null
"$openssl_bin" x509 -req -in "$out/quest-client.csr.pem" \
    -CA "$issuer_cert" -CAkey "$issuer_key" -set_serial "$(leaf_serial)" \
    -out "$out/quest-client.crt.pem" -days 825 \
    -extfile <(printf 'basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=clientAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid,issuer\n') >/dev/null
rm -f -- "$out/quest-client.csr.pem"

# --- PKCS#12 for the Android KeyChain import -------------------------------
p12_chain_file=$out/p12-chain.pem
cat $chain_tail > "$p12_chain_file"
# Android's cert installer is happiest with the legacy PBES1 container; fall
# back to the OpenSSL 3 default when the legacy provider is unavailable.
p12_args=(pkcs12 -export -in "$out/quest-client.crt.pem" -inkey "$out/quest-client.key.pem"
    -certfile "$p12_chain_file" -name "Schorl Quest LAN"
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
    printf 'SCHORL_TLS_CLIENT_CA=%s\n' "$client_ca"
} > "$out/schorl-lan.env"

# --- verify before handing anything out ------------------------------------
verify_leaf() { # LEAF
    if [[ -n "$intermediate_cert" ]]; then
        "$openssl_bin" verify -CAfile "$house_root_cert" -untrusted "$intermediate_cert" "$1" >/dev/null
    else
        "$openssl_bin" verify -CAfile "$out/ca.crt.pem" "$1" >/dev/null
    fi
}
verify_leaf "$out/host.crt.pem" || { echo 'Host certificate does not chain to its issuer' >&2; exit 1; }
verify_leaf "$out/quest-client.crt.pem" || { echo 'Client certificate does not chain to its issuer' >&2; exit 1; }
host_text=$("$openssl_bin" x509 -in "$out/host.crt.pem" -noout -text)
[[ $host_text == *"IP Address:$host_ip"* && $host_text == *"DNS:$host_name"* ]] ||
    { echo 'Host certificate is missing its SAN entries' >&2; exit 1; }
[[ $("$openssl_bin" x509 -in "$out/quest-client.crt.pem" -noout -ext extendedKeyUsage) == *'Client Authentication'* ]] ||
    { echo 'Client certificate is missing the clientAuth EKU' >&2; exit 1; }
[[ $("$openssl_bin" x509 -in "$out/host.crt.pem" -noout -ext extendedKeyUsage 2>/dev/null) == *'Server Authentication'* ]] ||
    { echo 'Host certificate is missing the serverAuth EKU' >&2; exit 1; }
[[ $(chain_cert_count "$out/host.crt.pem") == "$host_chain_count" ]] ||
    { echo "SCHORL_TLS_CERT must carry the leaf and its issuing chain (expected $host_chain_count)" >&2; exit 1; }
p12_read=(pkcs12 -in "$out/quest-client.p12"
    -passin env:SCHORL_LAN_CLIENT_P12_PASSWORD -nokeys -nomacver)
p12_certs=$("$openssl_bin" "${p12_read[@]}" -legacy 2>/dev/null | grep -c 'BEGIN CERTIFICATE' || true)
if [[ $p12_certs != "$p12_chain_count" ]]; then
    p12_certs=$("$openssl_bin" "${p12_read[@]}" 2>/dev/null | grep -c 'BEGIN CERTIFICATE' || true)
fi
[[ $p12_certs == "$p12_chain_count" ]] ||
    { echo "PKCS#12 must carry the client certificate and its chain (expected $p12_chain_count)" >&2; exit 1; }
# The Quest app's LanTls anchors the last certificate of the chain and
# requires it to be a self-signed CA.
last_pem=$("$openssl_bin" "${p12_read[@]}" -legacy 2>/dev/null | awk -v n="$p12_chain_count" '/BEGIN CERTIFICATE/{i++} i==n')
if [[ -z "$last_pem" ]]; then
    last_pem=$("$openssl_bin" "${p12_read[@]}" 2>/dev/null | awk -v n="$p12_chain_count" '/BEGIN CERTIFICATE/{i++} i==n')
fi
last_subject=$(printf '%s\n' "$last_pem" | "$openssl_bin" x509 -noout -subject | cut -d= -f2-)
last_issuer=$(printf '%s\n' "$last_pem" | "$openssl_bin" x509 -noout -issuer | cut -d= -f2-)
[[ $last_subject == "$last_issuer" ]] ||
    { echo 'The last PKCS#12 certificate must be the self-signed root the Quest anchors' >&2; exit 1; }
rm -f -- "$p12_chain_file"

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
if [[ -n "$intermediate_cert" ]]; then
    echo "Mode: house PKI (leafs signed by $(basename -- "$intermediate_cert"), root $(sha256_of "$house_root_cert" | cut -c1-16)…)"
else
    echo 'Mode: standalone CA (tests and sandboxes)'
fi
echo "CA certificate SHA-256: $(sha256_of "$client_ca")"
echo "Host certificate SHA-256: $(sha256_of "$out/host.crt.pem" | head -c 16)…  Subject: $("$openssl_bin" x509 -in "$out/host.crt.pem" -noout -subject)"
echo "Client certificate SHA-256: $(sha256_of "$out/quest-client.crt.pem" | head -c 16)…  Subject: $("$openssl_bin" x509 -in "$out/quest-client.crt.pem" -noout -subject)"
