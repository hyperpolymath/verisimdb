#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
# Copyright (c) Jonathan D.A. Jewell <j.d.a.jewell@open.ac.uk>
#
# cert-signer-openssl.sh --input MESSAGE_FILE
#
# Reference signer for VeriSimDB proof certificates (VERISIM_CERT_SIGNER).
# Contract, from VeriSim.Query.VCLProofCertificate:
#
#   - MESSAGE_FILE holds the raw 145-byte VSDB-PCERT-v1 message;
#   - on success: exit 0, stdout is the base64 of the 64-byte Ed25519
#     signature, one line;
#   - anything else: non-zero exit and no signature on stdout.
#
# The private key is a PEM Ed25519 key named by VERISIM_CERT_SIGNER_KEY_FILE.
# It is read by openssl only, never by VeriSimDB, and must not be stored in a
# repository. Provision it from the estate token vault. A vault or HSM client
# that honours the same contract can replace this script.
#
# The signer refuses anything that is not a VSDB-PCERT-v1 message, so the key
# cannot be used through it to sign for another protocol.
#
# POSIX sh; needs OpenSSL 3 (Ed25519 with `pkeyutl -rawin`).

set -eu

if [ "$#" -ne 2 ] || [ "$1" != "--input" ]; then
    echo "usage: $0 --input MESSAGE_FILE" >&2
    exit 2
fi
message=$2

if [ -z "${VERISIM_CERT_SIGNER_KEY_FILE:-}" ] || [ ! -r "$VERISIM_CERT_SIGNER_KEY_FILE" ]; then
    echo "cert-signer: VERISIM_CERT_SIGNER_KEY_FILE is unset or unreadable" >&2
    exit 2
fi

if [ ! -r "$message" ] || [ "$(wc -c < "$message")" -ne 145 ]; then
    echo "cert-signer: message is not 145 bytes" >&2
    exit 1
fi

# The 16-byte domain is "VSDB-PCERT-v1" followed by three NUL bytes.
domain=$(head -c 16 "$message" | od -An -tx1 | tr -d ' \n')
if [ "$domain" != "565344422d50434552542d7631000000" ]; then
    echo "cert-signer: message does not carry the VSDB-PCERT-v1 domain" >&2
    exit 1
fi

signature=$(openssl pkeyutl -sign -rawin -inkey "$VERISIM_CERT_SIGNER_KEY_FILE" -in "$message" | openssl base64 -A)

# A 64-byte signature is exactly 88 base64 characters.
if [ "${#signature}" -ne 88 ]; then
    echo "cert-signer: openssl did not produce a 64-byte signature" >&2
    exit 1
fi

printf '%s\n' "$signature"
