#!/usr/bin/env bash
set -euo pipefail

# End-to-end check of scripts/make-quest-lan-tls.sh with throwaway keys:
# rejection paths, certificate shape, PKCS#12 contents, file modes, and a real
# TLS 1.3 mutually authenticated handshake between the issued host and client
# material. No host state is touched; everything lives in a scratch directory.

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
openssl_bin=${SCHORL_LAN_OPENSSL:-openssl}
scratch=$(mktemp -d)
port=$(( 20000 + RANDOM % 20000 ))
server_pid=
trap '[[ -n "$server_pid" ]] && kill "$server_pid" 2>/dev/null; rm -rf -- "$scratch"' EXIT

command -v "$openssl_bin" >/dev/null || { echo 'openssl is required' >&2; exit 2; }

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

issue() {  # issue OUTPUT_DIR [extra env...]
    local out_dir=$1
    shift
    env "$@" SCHORL_LAN_CLIENT_P12_PASSWORD=test-password \
        SCHORL_LAN_HOST_IP=192.0.2.10 SCHORL_LAN_HOST_NAME=testhost \
        SCHORL_LAN_CLIENT_NAME=testquest \
        bash "$root/scripts/make-quest-lan-tls.sh" "$out_dir"
}

# --- rejection paths -------------------------------------------------------
expect_failure 'Set SCHORL_LAN_CLIENT_P12_PASSWORD' \
    env -u SCHORL_LAN_CLIENT_P12_PASSWORD \
    bash "$root/scripts/make-quest-lan-tls.sh" "$scratch/issue"
expect_failure 'Refusing to write LAN TLS material inside the repository' \
    env SCHORL_LAN_CLIENT_P12_PASSWORD=test-password \
    bash "$root/scripts/make-quest-lan-tls.sh" "$root/tmp-lan-tls-test"

# --- issue with throwaway material ------------------------------------------
issue "$scratch/issue" >/dev/null
for name in ca.crt.pem ca.key.pem host.crt.pem host.key.pem \
            quest-client.crt.pem quest-client.key.pem quest-client.p12 schorl-lan.env; do
    [[ -f "$scratch/issue/$name" ]] || { echo "Missing output: $name" >&2; exit 1; }
    [[ $(stat -c %a "$scratch/issue/$name") == 600 ]] || { echo "Not mode 600: $name" >&2; exit 1; }
done

# --- certificate shape -------------------------------------------------------
ca_text=$("$openssl_bin" x509 -in "$scratch/issue/ca.crt.pem" -noout -text)
[[ $ca_text == *'CA:TRUE'* && $ca_text == *'Certificate Sign'* ]] ||
    { echo 'CA certificate is not a CA' >&2; exit 1; }
ca_subject=$("$openssl_bin" x509 -in "$scratch/issue/ca.crt.pem" -noout -subject | cut -d= -f2-)
ca_issuer=$("$openssl_bin" x509 -in "$scratch/issue/ca.crt.pem" -noout -issuer | cut -d= -f2-)
[[ $ca_subject == "$ca_issuer" ]] ||
    { echo 'CA certificate is not self-signed' >&2; exit 1; }
[[ $("$openssl_bin" x509 -in "$scratch/issue/host.crt.pem" -noout -text) == *'IP Address:192.0.2.10'* ]] ||
    { echo 'Host certificate is missing its LAN IP SAN' >&2; exit 1; }
[[ $("$openssl_bin" x509 -in "$scratch/issue/quest-client.crt.pem" -noout -ext extendedKeyUsage) == *'Client Authentication'* ]] ||
    { echo 'Client certificate is missing the clientAuth EKU' >&2; exit 1; }
"$openssl_bin" verify -CAfile "$scratch/issue/ca.crt.pem" \
    "$scratch/issue/host.crt.pem" "$scratch/issue/quest-client.crt.pem" >/dev/null ||
    { echo 'Chain verification failed' >&2; exit 1; }
[[ $(grep -c 'BEGIN CERTIFICATE' "$scratch/issue/host.crt.pem") == 2 ]] ||
    { echo 'SCHORL_TLS_CERT file must carry leaf and CA' >&2; exit 1; }

# --- environment file --------------------------------------------------------
while IFS='=' read -r name value; do
    [[ -f "$value" ]] || { echo "Environment file points at a missing file: $name=$value" >&2; exit 1; }
    [[ $value == /* ]] || { echo "Environment file must be absolute: $name=$value" >&2; exit 1; }
done < "$scratch/issue/schorl-lan.env"
grep -q '^SCHORL_TLS_CERT=' "$scratch/issue/schorl-lan.env"
grep -q '^SCHORL_TLS_KEY=' "$scratch/issue/schorl-lan.env"
grep -q '^SCHORL_TLS_CLIENT_CA=' "$scratch/issue/schorl-lan.env"

# --- PKCS#12 ------------------------------------------------------------------
p12_certs=$("$openssl_bin" pkcs12 -in "$scratch/issue/quest-client.p12" \
    -passin pass:test-password -nokeys -nomacver -legacy 2>/dev/null | grep -c 'BEGIN CERTIFICATE' || true)
if [[ $p12_certs != 2 ]]; then
    p12_certs=$("$openssl_bin" pkcs12 -in "$scratch/issue/quest-client.p12" \
        -passin pass:test-password -nokeys -nomacver 2>/dev/null | grep -c 'BEGIN CERTIFICATE' || true)
fi
[[ $p12_certs == 2 ]] || { echo "PKCS#12 carries $p12_certs certificates, expected 2" >&2; exit 1; }
if "$openssl_bin" pkcs12 -in "$scratch/issue/quest-client.p12" \
        -passin pass:wrong-password -nokeys -legacy >/dev/null 2>&1 ||
   "$openssl_bin" pkcs12 -in "$scratch/issue/quest-client.p12" \
        -passin pass:wrong-password -nokeys >/dev/null 2>&1; then
    echo 'PKCS#12 accepted a wrong password' >&2
    exit 1
fi

# --- a real TLS 1.3 mutually authenticated handshake ---------------------------
"$openssl_bin" s_server -quiet -accept "127.0.0.1:$port" \
    -cert "$scratch/issue/host.crt.pem" -key "$scratch/issue/host.key.pem" \
    -CAfile "$scratch/issue/ca.crt.pem" -Verify 1 -tls1_3 \
    </dev/null >/dev/null 2>&1 &
server_pid=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
    if timeout 1 bash -c "</dev/tcp/127.0.0.1/$port" 2>/dev/null; then break; fi
    sleep 0.3
done

handshake=$(timeout 10 "$openssl_bin" s_client -brief \
    -connect "127.0.0.1:$port" -tls1_3 \
    -cert "$scratch/issue/quest-client.crt.pem" -key "$scratch/issue/quest-client.key.pem" \
    -CAfile "$scratch/issue/ca.crt.pem" </dev/null 2>&1) || true
[[ $handshake == *'Verification: OK'* ]] ||
    { printf 'Mutually authenticated handshake failed:\n%s\n' "$handshake" >&2; exit 1; }
printf 'Handshake: client certificate accepted, server verified\n'

reject=$(timeout 10 "$openssl_bin" s_client -brief \
    -connect "127.0.0.1:$port" -tls1_3 \
    -CAfile "$scratch/issue/ca.crt.pem" </dev/null 2>&1) || true
# The server certificate still verifies on this attempt; the required signal
# is the server rejecting the connection for the missing client certificate.
[[ $reject == *'alert certificate required'* ]] ||
    { printf 'Server accepted a client without a certificate:\n%s\n' "$reject" >&2; exit 1; }
printf 'Rejected: client without a certificate\n'

kill "$server_pid" 2>/dev/null || true
server_pid=

# --- house PKI mode: leafs from an intermediate under a root -------------------
mkdir -p "$scratch/house"
"$openssl_bin" req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 \
    -pkeyopt ec_param_enc:named_curve -nodes -keyout "$scratch/house/root.key.pem" \
    -out "$scratch/house/root.crt" -days 365 -subj '/CN=Test House Root CA' \
    -addext basicConstraints=critical,CA:TRUE,pathlen:2 \
    -addext keyUsage=critical,keyCertSign,cRLSign \
    -addext subjectKeyIdentifier=hash >/dev/null 2>&1
"$openssl_bin" req -new -newkey ec -pkeyopt ec_paramgen_curve:P-256 \
    -pkeyopt ec_param_enc:named_curve -nodes -keyout "$scratch/house/intermediate.key.pem" \
    -out "$scratch/house/intermediate.csr.pem" -subj '/CN=Test Schorl Intermediate CA' >/dev/null 2>&1
"$openssl_bin" x509 -req -in "$scratch/house/intermediate.csr.pem" \
    -CA "$scratch/house/root.crt" -CAkey "$scratch/house/root.key.pem" -CAcreateserial \
    -out "$scratch/house/intermediate.crt" -days 365 \
    -extfile <(printf 'basicConstraints=critical,CA:TRUE,pathlen:0\nkeyUsage=critical,keyCertSign,cRLSign\nextendedKeyUsage=serverAuth,clientAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid,issuer\n') >/dev/null 2>&1
rm -f -- "$scratch/house/intermediate.csr.pem" "$scratch/house/root.srl"

env SCHORL_LAN_CLIENT_P12_PASSWORD=test-password SCHORL_LAN_HOST_IP=192.0.2.10 \
    SCHORL_LAN_HOST_NAME=testhost SCHORL_LAN_CLIENT_NAME=testquest \
    SCHORL_LAN_ROOT_CERT="$scratch/house/root.crt" \
    SCHORL_LAN_INTERMEDIATE_CERT="$scratch/house/intermediate.crt" \
    SCHORL_LAN_INTERMEDIATE_KEY="$scratch/house/intermediate.key.pem" \
    bash "$root/scripts/make-quest-lan-tls.sh" "$scratch/issue2" >/dev/null
[[ ! -e $scratch/issue2/ca.crt.pem ]] || { echo 'house PKI mode must not create a standalone CA' >&2; exit 1; }
[[ $(grep -c 'BEGIN CERTIFICATE' "$scratch/issue2/host.crt.pem") == 3 ]] ||
    { echo 'house PKI host chain must carry leaf, intermediate and root' >&2; exit 1; }
grep -q "^SCHORL_TLS_CLIENT_CA=$scratch/house/intermediate.crt$" "$scratch/issue2/schorl-lan.env" ||
    { echo 'house PKI mode must trust only the intermediate for clients' >&2; exit 1; }
"$openssl_bin" verify -CAfile "$scratch/house/root.crt" -untrusted "$scratch/house/intermediate.crt" \
    "$scratch/issue2/host.crt.pem" "$scratch/issue2/quest-client.crt.pem" >/dev/null ||
    { echo 'house PKI leafs do not chain through the intermediate' >&2; exit 1; }
p12_certs=$("$openssl_bin" pkcs12 -in "$scratch/issue2/quest-client.p12" \
    -passin pass:test-password -nokeys -nomacver -legacy 2>/dev/null | grep -c 'BEGIN CERTIFICATE' || true)
if [[ $p12_certs != 3 ]]; then
    p12_certs=$("$openssl_bin" pkcs12 -in "$scratch/issue2/quest-client.p12" \
        -passin pass:test-password -nokeys -nomacver 2>/dev/null | grep -c 'BEGIN CERTIFICATE' || true)
fi
[[ $p12_certs == 3 ]] || { echo "house PKI PKCS#12 carries $p12_certs certificates, expected 3" >&2; exit 1; }
last_pem=$("$openssl_bin" pkcs12 -in "$scratch/issue2/quest-client.p12" \
    -passin pass:test-password -nokeys -nomacver -legacy 2>/dev/null | awk '/BEGIN CERTIFICATE/{i++} i==3')
[[ -z $last_pem ]] && last_pem=$("$openssl_bin" pkcs12 -in "$scratch/issue2/quest-client.p12" \
    -passin pass:test-password -nokeys -nomacver 2>/dev/null | awk '/BEGIN CERTIFICATE/{i++} i==3')
last_subject=$(printf '%s\n' "$last_pem" | "$openssl_bin" x509 -noout -subject | cut -d= -f2-)
last_issuer=$(printf '%s\n' "$last_pem" | "$openssl_bin" x509 -noout -issuer | cut -d= -f2-)
[[ $last_subject == "$last_issuer" ]] ||
    { echo 'house PKI PKCS#12 must end at the self-signed root for the Quest anchor' >&2; exit 1; }
[[ $last_subject == $("$openssl_bin" x509 -in "$scratch/house/root.crt" -noout -subject | cut -d= -f2-) ]] ||
    { echo 'house PKI PKCS#12 root is not the configured house root' >&2; exit 1; }

port2=$(( 20000 + RANDOM % 20000 ))
"$openssl_bin" x509 -in "$scratch/issue2/host.crt.pem" > "$scratch/house/host-leaf.pem"
"$openssl_bin" s_server -quiet -accept "127.0.0.1:$port2" \
    -cert "$scratch/house/host-leaf.pem" -cert_chain "$scratch/house/intermediate.crt" \
    -key "$scratch/issue2/host.key.pem" \
    -CAfile "$scratch/house/root.crt" -Verify 1 -tls1_3 \
    </dev/null >/dev/null 2>&1 &
server_pid=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
    if timeout 1 bash -c "</dev/tcp/127.0.0.1/$port2" 2>/dev/null; then break; fi
    sleep 0.3
done
handshake2=$(timeout 10 "$openssl_bin" s_client -brief \
    -connect "127.0.0.1:$port2" -tls1_3 \
    -cert "$scratch/issue2/quest-client.crt.pem" -cert_chain "$scratch/house/intermediate.crt" \
    -key "$scratch/issue2/quest-client.key.pem" \
    -CAfile "$scratch/house/root.crt" </dev/null 2>&1) || true
[[ $handshake2 == *'Verification: OK'* ]] ||
    { printf 'House PKI handshake failed:\n%s\n' "$handshake2" >&2; exit 1; }
printf 'Handshake: house PKI chain (leaf + intermediate + root) accepted\n'
kill "$server_pid" 2>/dev/null || true
server_pid=

echo 'Quest LAN TLS issuance tests passed'
